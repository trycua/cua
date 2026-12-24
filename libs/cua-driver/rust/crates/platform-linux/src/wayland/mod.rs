// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Native-Wayland backend.
//!
//! Used when the experimental backend is enabled under a Wayland compositor.
//! Enumerates toplevels via `zwlr_foreign_toplevel_manager_v1` or the generic
//! staging `ext_foreign_toplevel_list_v1`, captures per-output screenshots via
//! `zwlr_screencopy_manager_v1` + `wl_shm` (native — `grim` remains a
//! fallback), and synthesises pointer / scroll / drag input via
//! `zwlr_virtual_pointer_v1`. Window-scoped screenshots copy the toplevel
//! itself where `ext_foreign_toplevel_image_capture_source_manager_v1` names
//! it; otherwise they use output crops only for visible, compositor-attested
//! surfaces and return a typed identity error.

mod compositor_peer;
mod cua_compositor_capture;
mod dynamic_library;
pub mod ext_screencopy;
pub mod ext_toplevel;
pub mod hyprland;
pub mod hyprland_capture;
mod hyprland_compatibility;
mod identity;
mod shm;
pub(crate) mod window_tree;
use identity::{listed_pid_ownership, remember_listed_windows, windows as ids};
pub use identity::{
    observed_window_origin, remember_observed_window_origins, window_was_listed_for_pid,
};
mod frame;
pub mod hyprland_input;
pub mod keyboard_route;
pub mod kwin_access;
pub mod kwin_capture;
pub(crate) mod kwin_gate;
pub mod kwin_helper;
#[cfg(feature = "portal-input")]
mod kwin_keystate;
use frame::{DesktopFrame, DesktopSnapshot};
pub(crate) mod logical_layout;
pub mod niri;
pub use niri::keyboard::call_budget as niri_keyboard_budget;
pub(crate) use niri::AimedPoint;
pub mod overlay;
pub(crate) mod portal;
pub mod portal_screenshot;
mod primary_seat;
#[cfg(any(feature = "portal-input", test))]
mod region_route;
pub mod shell_helper;
pub mod sway_ipc;
mod text_keys;
pub mod umbriel_ipc;
mod xkb;
pub(crate) use text_keys::NOTHING_TYPED;
mod virtual_keyboard;
// RemoteDesktop/libei input is portable and ships in release binaries.
#[cfg(feature = "portal-input")]
pub mod libei;
// PipeWire ScreenCast capture backs the portal video route for compositors
// without wlr-screencopy (KDE/KWin).
#[cfg(feature = "portal-capture")]
pub(crate) mod libpipewire;
#[cfg(feature = "portal-capture")]
pub(crate) mod portal_screencast;

/// Whether the GNOME/KDE RemoteDesktop + libei input backend is compiled in.
pub const PORTAL_INPUT_ENABLED: bool = cfg!(feature = "portal-input");

use crate::capture::{pixels, rgba_frame};
use compositor_peer::session;
use cua_driver_core::action_record::ActionTransport;
use cua_driver_core::image_utils::{CapturedImage, RgbaFrame};
use std::collections::{HashMap, HashSet};

use keyboard_route::{Keyboard, KeyboardVia};

use wayland_client::{
    event_created_child,
    protocol::{
        wl_buffer::WlBuffer,
        wl_callback::WlCallback,
        wl_output::{self, WlOutput},
        wl_pointer::{Axis, AxisSource, ButtonState},
        wl_registry,
        wl_seat::WlSeat,
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
    },
    Connection, Dispatch, Proxy, QueueHandle, WEnum,
};
use wayland_protocols_wlr::foreign_toplevel::v1::client::{
    zwlr_foreign_toplevel_handle_v1::{self as ftl_handle, ZwlrForeignToplevelHandleV1},
    zwlr_foreign_toplevel_manager_v1::{
        self as ftl_manager, ZwlrForeignToplevelManagerV1, EVT_TOPLEVEL_OPCODE,
    },
};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1::{self as scrcopy_frame, ZwlrScreencopyFrameV1},
    zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};

/// Linux evdev BTN_LEFT — the button code the virtual-pointer protocol expects.
const BTN_LEFT: u32 = 0x110;

use crate::routes::{
    Backend, CursorReadout, CursorReadoutRoute, DesktopDrag, DesktopPointerRoute, KeyboardRoute,
    Outcome,
};
use crate::x11::WindowInfo;

pub use crate::desktop::ENABLE_WAYLAND_ENV;
use crate::input::Request;

/// True when this is an opted-in Wayland desktop session
/// ([`crate::desktop::Desktop::Wayland`]).
///
/// The Wayland backend covers toplevel enumeration, per-output capture
/// (native screencopy + a `grim` fallback), and virtual-pointer /
/// virtual-keyboard input via the wlroots protocols. Per-window image
/// capture still depends on the staging `ext-image-copy-capture-v1`
/// protocol, so the backend stays OFF by default and a pure-Wayland
/// session is reported as unsupported unless the user explicitly sets
/// `CUA_DRIVER_RS_ENABLE_WAYLAND=1`.
///
/// GNOME and KDE export `DISPLAY` for XWayland even when the target and the
/// desktop are native Wayland, so `DISPLAY` never disables Wayland. Input
/// chooses wlroots or libei/portal from live compositor capabilities inside
/// the `wayland::*` input functions.
pub fn is_wayland() -> bool {
    matches!(
        crate::desktop::desktop(),
        crate::desktop::Desktop::Wayland(_)
    )
}

/// Reason string when X11 input injection cannot possibly work, so callers
/// **fail loudly** instead of falling through to an X11 path that no-ops yet
/// reports success. Triggers only on a *pure* Wayland session — `WAYLAND_DISPLAY`
/// set, no X11 `DISPLAY` — with the native-Wayland backend NOT opted in (so
/// [`is_wayland`] is false and the X11 path would be chosen). XWayland sessions
/// (where `DISPLAY` is set) and X11 sessions return `None` and proceed normally.
/// See #1921.
pub fn wayland_input_unavailable_reason() -> Option<String> {
    if matches!(
        crate::desktop::desktop(),
        crate::desktop::Desktop::XWayland(_)
    ) && std::env::var_os("DISPLAY").is_none()
    {
        Some(format!(
            "input cannot be delivered: pure Wayland session (no X11 DISPLAY) and \
             the native-Wayland input backend is not enabled. Set {}=1 to enable \
             the Wayland backend (wlroots compositors: sway, labwc, hyprland), or \
             run the target under XWayland so an X11 DISPLAY is available.",
            ENABLE_WAYLAND_ENV
        ))
    } else {
        None
    }
}

fn wl_sockets(dir: &str) -> std::collections::HashSet<String> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| {
            n.strip_prefix("wayland-")
                .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        })
        .collect()
}

/// "Bring your own compositor": if `CUA_WAYLAND_NEST` is set, spawn a private
/// **headless wlroots compositor** (labwc by default) and point this process —
/// and therefore every app it launches (`launch_app`), every capture (`grim`),
/// and all enumeration/injection — at it via `WAYLAND_DISPLAY`. This lets
/// cua-driver automate apps in its **own** Wayland session on ANY host,
/// including KDE (kwin) and GNOME (mutter) which expose no client protocols for
/// this, without ever touching the host compositor or its focus. Idempotent.
pub fn ensure_nested_session() {
    use std::sync::OnceLock;
    static DONE: OnceLock<()> = OnceLock::new();
    if std::env::var_os("CUA_WAYLAND_NEST").is_none() {
        return;
    }
    DONE.get_or_init(|| {
        let xdg = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/run/user/0".into());
        let comp = std::env::var("CUA_WAYLAND_NEST_COMPOSITOR").unwrap_or_else(|_| "labwc".into());
        let before = wl_sockets(&xdg);
        let spawned = std::process::Command::new(&comp)
            .env("WLR_BACKENDS", "headless")
            .env("WLR_RENDERER", "pixman")
            .env("WLR_RENDERER_ALLOW_SOFTWARE", "1")
            .env("WLR_LIBINPUT_NO_DEVICES", "1")
            .env("WLR_HEADLESS_OUTPUTS", "1")
            .env_remove("WAYLAND_DISPLAY") // headless: do not nest into the host compositor
            .env_remove("DISPLAY")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        match spawned {
            Ok(child) => {
                std::mem::forget(child); // keep the compositor alive for our lifetime
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
                loop {
                    if let Some(sock) = wl_sockets(&xdg).difference(&before).min().cloned() {
                        std::env::set_var("WAYLAND_DISPLAY", &sock);
                        std::env::remove_var("DISPLAY");
                        crate::desktop::reclassify();
                        // Publish the nested socket so external tools (e.g. a
                        // `grim` recorder) can target the same session we drive.
                        let _ = std::fs::write(format!("{xdg}/.cua-nested-display"), &sock);
                        tracing::info!("cua nested compositor '{comp}' up: WAYLAND_DISPLAY={sock}");
                        break;
                    }
                    if std::time::Instant::now() >= deadline {
                        tracing::error!(
                            "cua nested compositor '{comp}': no Wayland socket appeared"
                        );
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(200));
                }
            }
            Err(e) => tracing::error!("cua nested compositor '{comp}' spawn failed: {e}"),
        }
    });
}

#[derive(Default)]
struct Toplevel {
    title: String,
    app_id: String,
    closed: bool,
    activated: bool,
}

#[derive(Clone, Debug)]
struct ToplevelIdentity {
    title: String,
    app_id: String,
}

fn remember_identity(id: u64, toplevel: &Toplevel) {
    ids().name(id, &toplevel.title, &toplevel.app_id);
}

fn identity_for(id: u64) -> Option<ToplevelIdentity> {
    ids()
        .label(id)
        .or_else(|| {
            window_tree::by_id(id).map(|window| ToplevelIdentity {
                title: window.title,
                app_id: window.app_id,
            })
        })
        .or_else(|| {
            crate::atspi::list_windows(None)
                .into_iter()
                .find(|window| window.xid == id || u64::from(window.xid as u32) == id)
                .map(|window| ToplevelIdentity {
                    title: window.title,
                    app_id: window.app_name,
                })
        })
}

fn matching_handle(state: &State, id: u64) -> Option<ZwlrForeignToplevelHandleV1> {
    if let Some(identity) = identity_for(id) {
        let by_title = state.toplevels.iter().find_map(|(protocol_id, toplevel)| {
            (!identity.title.is_empty() && toplevel.title == identity.title)
                .then(|| state.handles.get(protocol_id).cloned())
                .flatten()
        });
        return by_title.or_else(|| {
            state.toplevels.iter().find_map(|(protocol_id, toplevel)| {
                (!identity.app_id.is_empty() && toplevel.app_id == identity.app_id)
                    .then(|| state.handles.get(protocol_id).cloned())
                    .flatten()
            })
        });
    }

    let protocol_id = u32::try_from(id).ok()?;
    state.handles.get(&protocol_id).cloned()
}

/// Per-capture in-flight state populated by the screencopy frame Dispatch.
#[derive(Default)]
struct CaptureState {
    buffer: Option<(wl_shm::Format, u32, u32, u32)>,
    y_invert: bool,
    ready: bool,
    failed: bool,
}

#[derive(Default)]
struct State {
    manager: Option<ZwlrForeignToplevelManagerV1>,
    toplevels: HashMap<u32, Toplevel>,
    // Live handles + a seat, kept so `click` can `activate` a target toplevel by
    // its window_id (foreign-toplevel protocol id) — the focus-based input model.
    handles: HashMap<u32, ZwlrForeignToplevelHandleV1>,
    seats: primary_seat::Seats<WlSeat>,
    // Virtual-pointer manager + output dimensions, so `click` can land a real
    // button press at the output centre (over the just-activated window).
    vptr_manager: Option<ZwlrVirtualPointerManagerV1>,
    output: Option<WlOutput>,
    /// Every advertised output and its wl_output v4 name, so a niri window
    /// capture can copy the output the window is on instead of only the first.
    outputs: Vec<(WlOutput, Option<String>)>,
    /// wl_output v4 name of `output`, the output screencopy copies.
    output_name: Option<String>,
    // Logical (post-transform) output size: virtual-pointer absolute motion
    // maps onto the output's logical box, so rotated outputs swap axes.
    output_w: u32,
    output_h: u32,
    output_mode: (u32, u32),
    output_transform: u32,
    // Native screencopy capture state.
    scrcopy_manager: Option<ZwlrScreencopyManagerV1>,
    shm: Option<WlShm>,
    capture: CaptureState,
}

wayland_client::delegate_dispatch!(State: [WlCallback: Answered] => Answered);

// ── Bounded Wayland waits (niri) ─────────────────────────────────────────────

/// How long one round trip with niri may take.
const NIRI_ROUNDTRIP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);
/// A niri pointer action's deadline when its worker serves no tool call
/// with one (see [`crate::input::action`]).
const NIRI_POINTER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(12);

/// The connection may still be usable after a timeout.
#[derive(Debug)]
struct RoundTripTimedOut;

impl std::fmt::Display for RoundTripTimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("niri did not answer a Wayland round trip in time")
    }
}

impl std::error::Error for RoundTripTimedOut {}

/// Set when the `wl_display.sync` of a [`bounded_roundtrip`] is answered.
#[derive(Clone, Default)]
struct Answered(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl<D: Dispatch<WlCallback, Answered>> Dispatch<WlCallback, Answered, D> for Answered {
    fn event(
        _: &mut D,
        _: &WlCallback,
        _: wayland_client::protocol::wl_callback::Event,
        answered: &Answered,
        _: &Connection,
        _: &QueueHandle<D>,
    ) {
        answered.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Dispatch events until `done(state)` or the deadline expires. Equivalent to
/// `blocking_dispatch` but with a hard timeout, so a compositor that never
/// answers (or a damage-gated copy) cannot wedge the recording hook path.
fn dispatch_until<S: 'static>(
    queue: &mut wayland_client::EventQueue<S>,
    state: &mut S,
    deadline: std::time::Instant,
    what: &str,
    done: impl Fn(&S) -> bool,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        poll_until(queue, state, deadline, done)?,
        "wayland capture timed out waiting for {what}"
    );
    Ok(())
}

fn poll_until<S: 'static>(
    queue: &mut wayland_client::EventQueue<S>,
    state: &mut S,
    deadline: std::time::Instant,
    done: impl Fn(&S) -> bool,
) -> anyhow::Result<bool> {
    use anyhow::Context as _;
    use std::os::fd::AsRawFd as _;
    loop {
        queue
            .dispatch_pending(state)
            .context("wayland dispatch failed")?;
        if done(state) {
            return Ok(true);
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Ok(false);
        }
        queue.flush().context("wayland flush failed")?;
        let Some(guard) = queue.prepare_read() else {
            continue; // events already queued — dispatch them
        };
        let fd = guard.connection_fd().as_raw_fd();
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let timeout_ms = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
        let n = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err).context("poll on wayland fd failed");
        }
        if n == 0 {
            continue;
        }
        match guard.read() {
            Ok(_) => {}
            // Another reader (none in practice — one connection per capture)
            // or a spurious wakeup; loop and retry.
            Err(wayland_client::backend::WaylandError::Io(e))
                if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e).context("wayland read failed"),
        }
    }
}

/// Send `wl_display.sync` and dispatch until niri answers or `deadline`
/// (at most [`NIRI_ROUNDTRIP_TIMEOUT`] away) passes. `EventQueue::roundtrip`
/// blocks until the compositor answers, so a stalled niri would hang the
/// call and leave a pressed button held.
fn bounded_roundtrip<D>(
    connection: &Connection,
    queue: &mut wayland_client::EventQueue<D>,
    state: &mut D,
    deadline: std::time::Instant,
) -> anyhow::Result<()>
where
    D: Dispatch<WlCallback, Answered> + 'static,
{
    let deadline = deadline.min(std::time::Instant::now() + NIRI_ROUNDTRIP_TIMEOUT);
    let answered = Answered::default();
    connection.display().sync(&queue.handle(), answered.clone());
    if !poll_until(queue, state, deadline, |_| {
        answered.0.load(std::sync::atomic::Ordering::Acquire)
    })? {
        return Err(RoundTripTimedOut.into());
    }
    Ok(())
}

/// A round trip bounded by `deadline` on niri; elsewhere the blocking one
/// other compositors have always used.
fn sync_by<S: Dispatch<WlCallback, Answered> + 'static>(
    connection: &Connection,
    queue: &mut wayland_client::EventQueue<S>,
    state: &mut S,
    deadline: Option<std::time::Instant>,
) -> anyhow::Result<()> {
    match deadline {
        Some(deadline) => bounded_roundtrip(connection, queue, state, deadline),
        None => queue.roundtrip(state).map(drop).map_err(Into::into),
    }
}

/// The Wayland connection for capture or pointer input: on niri, a socket
/// connected within a deadline and proven to reach the recognised niri.
fn wayland_connection(niri: bool) -> anyhow::Result<Connection> {
    if niri {
        return Ok(Connection::from_socket(niri::attested_wayland_socket()?)?);
    }
    Ok(Connection::connect_to_env()?)
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            if interface == ZwlrForeignToplevelManagerV1::interface().name {
                let v = version.min(3);
                state.manager =
                    Some(registry.bind::<ZwlrForeignToplevelManagerV1, _, _>(name, v, qh, ()));
            } else if interface == WlSeat::interface().name {
                let v = version.min(7);
                state
                    .seats
                    .add(registry.bind::<WlSeat, _, _>(name, v, qh, ()));
            } else if interface == ZwlrVirtualPointerManagerV1::interface().name {
                state.vptr_manager = Some(registry.bind::<ZwlrVirtualPointerManagerV1, _, _>(
                    name,
                    version.min(2),
                    qh,
                    (),
                ));
            } else if interface == WlOutput::interface().name {
                let out = registry.bind::<WlOutput, _, _>(name, version.min(4), qh, ());
                state.outputs.push((out.clone(), None));
                if state.output.is_none() {
                    state.output = Some(out);
                }
            } else if interface == ZwlrScreencopyManagerV1::interface().name {
                state.scrcopy_manager = Some(registry.bind::<ZwlrScreencopyManagerV1, _, _>(
                    name,
                    version.min(3),
                    qh,
                    (),
                ));
            } else if interface == WlShm::interface().name {
                state.shm = Some(registry.bind::<WlShm, _, _>(name, version.min(1), qh, ()));
            }
        }
    }
}

impl Dispatch<WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        seat: &WlSeat,
        event: wayland_client::protocol::wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wayland_client::protocol::wl_seat::Event::Name { name } = event {
            state.seats.name(seat, name);
        }
    }
}

/// Whether a `wl_output.mode` event carries the protocol's `current` flag.
/// Compositors such as Mir emit every connector mode in order with only the
/// active mode flagged `current`, so accepting unflagged trailing modes would
/// overwrite the active output dimensions with a smaller resolution.
fn is_current_output_mode(flags: WEnum<wl_output::Mode>) -> bool {
    match flags {
        WEnum::Value(mode) => mode.contains(wl_output::Mode::Current),
        WEnum::Unknown(bits) => bits & wl_output::Mode::Current.bits() != 0,
    }
}

impl Dispatch<WlOutput, ()> for State {
    fn event(
        state: &mut Self,
        output: &WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = &event {
            if let Some(entry) = state
                .outputs
                .iter_mut()
                .find(|(handle, _)| handle == output)
            {
                entry.1 = Some(name.clone());
            }
            if state.output.as_ref() == Some(output) {
                state.output_name = Some(name.clone());
            }
            return;
        }
        if state.output.as_ref() != Some(output) {
            return;
        }
        // Track only the primary output's current mode so virtual-pointer
        // extents and the origin-centre default match the active resolution
        // rather than trailing non-current modes or secondary outputs. Modes
        // are reported in the panel's native orientation; the geometry
        // transform turns them into the logical frame input coordinates use.
        match event {
            wl_output::Event::Mode {
                flags,
                width,
                height,
                ..
            } if is_current_output_mode(flags) && width > 0 && height > 0 => {
                state.output_mode = (width as u32, height as u32);
            }
            wl_output::Event::Geometry {
                transform: WEnum::Value(transform),
                ..
            } => {
                state.output_transform = transform as u32;
            }
            _ => return,
        }
        (state.output_w, state.output_h) =
            logical_output_size(state.output_mode, state.output_transform);
    }
}

wayland_client::delegate_noop!(State: ignore ZwlrVirtualPointerManagerV1);

wayland_client::delegate_noop!(State: ignore ZwlrVirtualPointerV1);

wayland_client::delegate_noop!(State: ignore WlShm);

wayland_client::delegate_noop!(State: ignore WlShmPool);

wayland_client::delegate_noop!(State: ignore WlBuffer);

wayland_client::delegate_noop!(State: ignore ZwlrScreencopyManagerV1);

impl Dispatch<ZwlrScreencopyFrameV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwlrScreencopyFrameV1,
        event: scrcopy_frame::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            scrcopy_frame::Event::Buffer {
                format,
                width,
                height,
                stride,
            } => {
                if let WEnum::Value(format) = format {
                    state.capture.buffer = Some((format, width, height, stride));
                } else {
                    state.capture.failed = true;
                }
            }
            scrcopy_frame::Event::Flags {
                flags: WEnum::Value(f),
            } => {
                state.capture.y_invert = f.contains(scrcopy_frame::Flags::YInvert);
            }
            scrcopy_frame::Event::Ready { .. } => {
                state.capture.ready = true;
            }
            scrcopy_frame::Event::Failed => {
                state.capture.failed = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for State {
    fn event(
        _state: &mut Self,
        _: &ZwlrForeignToplevelManagerV1,
        _event: ftl_manager::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // The `toplevel` event creates a handle object (see event_created_child!);
        // the handle's own events carry the title/app_id we collect below.
    }

    event_created_child!(State, ZwlrForeignToplevelManagerV1, [
        EVT_TOPLEVEL_OPCODE => (ZwlrForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ZwlrForeignToplevelHandleV1, ()> for State {
    fn event(
        state: &mut Self,
        handle: &ZwlrForeignToplevelHandleV1,
        event: ftl_handle::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let id = handle.id().protocol_id();
        state.handles.entry(id).or_insert_with(|| handle.clone());
        let tl = state.toplevels.entry(id).or_default();
        match event {
            ftl_handle::Event::Title { title } => tl.title = title,
            ftl_handle::Event::AppId { app_id } => tl.app_id = app_id,
            ftl_handle::Event::State { state } => {
                tl.activated = foreign_toplevel_state_is_activated(&state)
            }
            ftl_handle::Event::Closed => tl.closed = true,
            _ => {}
        }
    }
}

fn foreign_toplevel_state_is_activated(state: &[u8]) -> bool {
    state
        .chunks_exact(std::mem::size_of::<u32>())
        .any(|bytes| u32::from_ne_bytes(bytes.try_into().expect("four-byte state")) == 2)
}

#[derive(Debug, thiserror::Error)]
#[error("compositor does not expose {0}")]
struct ProtocolUnsupported(&'static str);

/// Enumerate native Wayland toplevels via wlr-foreign-toplevel-management.
/// `xid` begins as the foreign-toplevel handle's connection-scoped protocol id.
/// The dispatcher replaces it with a stable compositor or AT-SPI identity when
/// available. pid is unknown (not exposed by the protocol); geometry is 0
/// (the protocol does not surface position/size). app_id is folded into the
/// title (`"<title> [<app_id>]"`) so callers matching on either still match.
pub fn list_windows() -> anyhow::Result<Vec<WindowInfo>> {
    list_windows_with_sway(None)
}

fn list_windows_with_sway(
    prefetched_sway: Option<&[window_tree::Window]>,
) -> anyhow::Result<Vec<WindowInfo>> {
    let conn = Connection::connect_to_env()?;
    let mut queue = conn.new_event_queue::<State>();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());

    let mut state = State::default();
    queue.roundtrip(&mut state)?; // registry globals -> bind manager
    if state.manager.is_none() {
        return Err(ProtocolUnsupported("zwlr_foreign_toplevel_manager_v1").into());
    }
    // Manager emits a `toplevel` per window; each handle then emits title/app_id
    // and a `done`. A few roundtrips drain the initial enumeration.
    for _ in 0..4 {
        queue.roundtrip(&mut state)?;
    }

    let owned_sway;
    let sway_windows = match prefetched_sway {
        Some(windows) => windows,
        None => {
            owned_sway = sway_ipc::list_windows().unwrap_or_default();
            owned_sway.as_slice()
        }
    };
    let mut used_sway_ids = HashSet::new();
    let mut out = Vec::new();
    for (id, tl) in &state.toplevels {
        if tl.closed {
            continue;
        }
        let title = if tl.app_id.is_empty() {
            tl.title.clone()
        } else {
            format!("{} [{}]", tl.title, tl.app_id)
        };
        let sway = sway_windows
            .iter()
            .find(|window| {
                !used_sway_ids.contains(&window.id)
                    && !tl.title.is_empty()
                    && window.title == tl.title
            })
            .or_else(|| {
                sway_windows.iter().find(|window| {
                    !used_sway_ids.contains(&window.id)
                        && !tl.app_id.is_empty()
                        && window.app_id == tl.app_id
                })
            });
        let stable_id = sway.map(|window| window.id).unwrap_or(*id as u64);
        if let Some(window) = sway {
            used_sway_ids.insert(window.id);
        }
        if sway.is_none() {
            remember_identity(stable_id, tl);
        }
        out.push(WindowInfo {
            xid: stable_id,
            pid: sway.map(|window| window.pid),
            app_name: tl.app_id.clone(),
            title,
            is_on_screen: sway.map(|window| window.visible).unwrap_or(true),
            z_index: None,
            x: sway.map(|window| window.x).unwrap_or(0),
            y: sway.map(|window| window.y).unwrap_or(0),
            width: sway.map(|window| window.width).unwrap_or(0),
            height: sway.map(|window| window.height).unwrap_or(0),
        });
    }
    Ok(out)
}

// ── Capture (native screencopy + grim fallback) ──────────────────────────────

/// Capture the first output through wlroots. Some compositors only expose
/// an output to grim, which already returns encoded bytes.
fn capture_output() -> anyhow::Result<CapturedImage> {
    match screencopy_output(None) {
        Ok((frame, _)) => Ok(CapturedImage::Rgba(frame)),
        Err(e) => {
            tracing::warn!("native screencopy failed, falling back to grim: {e}");
            capture_via_grim().map(CapturedImage::Png)
        }
    }
}

/// Shell out to `grim -t png -` — the wlroots reference screenshot tool. Kept
/// as the last-resort fallback for compositors that hide screencopy.
fn capture_via_grim() -> anyhow::Result<Vec<u8>> {
    let out = std::process::Command::new("grim")
        .args(["-t", "png", "-"])
        .output()?;
    if !out.status.success() {
        anyhow::bail!("grim failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    if out.stdout.is_empty() {
        anyhow::bail!("grim produced no output");
    }
    Ok(out.stdout)
}

/// Copy the named output, or the first one advertised by the compositor.
fn screencopy_output(wanted: Option<&str>) -> anyhow::Result<(RgbaFrame, Option<String>)> {
    // The whole copy, connection included, waits at most this long.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    // On niri every round trip is bounded by it as well, so a stalled niri
    // ends the capture at the deadline instead of hanging it.
    let niri = niri::is_session();
    let bounded = niri.then_some(deadline);
    let conn = wayland_connection(niri)?;
    let mut queue = conn.new_event_queue::<State>();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());

    let mut state = State::default();
    sync_by(&conn, &mut queue, &mut state, bounded)?;
    sync_by(&conn, &mut queue, &mut state, bounded)?; // outputs report their Mode

    let manager = state
        .scrcopy_manager
        .clone()
        .ok_or_else(|| anyhow::anyhow!("compositor does not expose zwlr_screencopy_manager_v1"))?;
    let shm = state
        .shm
        .clone()
        .ok_or_else(|| anyhow::anyhow!("compositor does not expose wl_shm"))?;
    let output = match wanted {
        Some(name) => state
            .outputs
            .iter()
            .find(|(_, output_name)| output_name.as_deref() == Some(name))
            .map(|(output, _)| output.clone())
            .ok_or_else(|| anyhow::anyhow!("compositor exposed no wl_output named {name:?}"))?,
        None => state
            .output
            .clone()
            .ok_or_else(|| anyhow::anyhow!("compositor exposed no wl_output to capture"))?,
    };

    let frame = manager.capture_output(0, &output, &qh, ());
    // Drain Buffer / Flags events; spin until Ready or Failed (or timeout).
    dispatch_until(&mut queue, &mut state, deadline, "screencopy buffer", |s| {
        s.capture.failed || s.capture.ready || s.capture.buffer.is_some()
    })?;
    let params = state
        .capture
        .buffer
        .filter(|_| !state.capture.failed && !state.capture.ready)
        .ok_or_else(|| anyhow::anyhow!("screencopy failed before buffer negotiation"))?;
    let buffer = shm::Buffer::create(&shm, &qh, params)?;
    frame.copy(&buffer.object);
    dispatch_until(&mut queue, &mut state, deadline, "screencopy frame", |s| {
        s.capture.failed || s.capture.ready
    })?;
    frame.destroy();
    if state.capture.failed {
        anyhow::bail!("compositor signalled screencopy failure");
    }
    let frame = buffer.read(state.capture.y_invert)?.into_rgba()?;
    let name = state
        .outputs
        .iter()
        .find(|(handle, _)| handle == &output)
        .and_then(|(_, name)| name.clone());
    Ok((frame, name))
}

/// A Wayland output crop cannot prove which surface supplied its pixels. This
/// is especially unsafe for off-workspace XWayland windows: their X11 geometry
/// can crop the active workspace at the requested coordinates.
#[derive(Debug)]
pub struct SurfaceIdentityUnproven {
    window_id: u64,
    reason: std::borrow::Cow<'static, str>,
}

impl std::fmt::Display for SurfaceIdentityUnproven {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "surface_identity_unproven: Wayland capture cannot prove pixels belong to window {}: {}",
            self.window_id, self.reason
        )
    }
}

impl std::error::Error for SurfaceIdentityUnproven {}

pub fn is_surface_identity_unproven(error: &anyhow::Error) -> bool {
    error.downcast_ref::<SurfaceIdentityUnproven>().is_some()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct WaylandWindowCrop {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

fn surface_identity_unproven(
    window_id: u64,
    reason: impl Into<std::borrow::Cow<'static, str>>,
) -> anyhow::Error {
    SurfaceIdentityUnproven {
        window_id,
        reason: reason.into(),
    }
    .into()
}

fn attested_wayland_crop(
    xid: u64,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    visible: bool,
) -> anyhow::Result<WaylandWindowCrop> {
    if !visible {
        return Err(surface_identity_unproven(
            xid,
            "the compositor reports the surface is not visible on the active workspace",
        ));
    }
    if width == 0 || height == 0 {
        return Err(surface_identity_unproven(
            xid,
            "the compositor reports empty surface geometry",
        ));
    }
    Ok(WaylandWindowCrop {
        x,
        y,
        width,
        height,
    })
}

/// Resolve a crop only from compositor-owned metadata that also proves the
/// surface is present on the currently rendered workspace. X11 geometry and
/// AT-SPI bounds are intentionally insufficient: an off-workspace XWayland
/// window retains both while the output contains another application's pixels.
fn wayland_window_crop(xid: u64) -> anyhow::Result<WaylandWindowCrop> {
    if let Some(window) = window_tree::by_id(xid) {
        return attested_wayland_crop(
            xid,
            window.x,
            window.y,
            window.width,
            window.height,
            window.visible,
        );
    }
    Err(surface_identity_unproven(
        xid,
        "no compositor-attested window geometry is available",
    ))
}

/// Copy the toplevel an ext-foreign-toplevel-list window_id names, or `None`
/// when the window was not listed through that protocol. When an explicit
/// `pid` is provided, fail closed unless that PID is the live, verified owner
/// of `xid`.
fn ext_toplevel_capture(xid: u64, pid: Option<u32>) -> Option<anyhow::Result<RgbaFrame>> {
    if let Some(identifier) = ext_toplevel::identifier_for(xid) {
        if let Some(pid) = pid {
            if let Err(error) = crate::foreign_toplevel_pid::verify_capture_ownership(
                pid,
                xid,
                listed_pid_ownership(pid, xid),
            ) {
                return Some(Err(error));
            }
        }
        return Some(ext_screencopy::screenshot_toplevel(&identifier));
    }
    if !umbriel_ipc::is_session() {
        return None;
    }
    let window = umbriel_ipc::list_windows().and_then(|ws| ws.into_iter().find(|w| w.id == xid));
    if let Some(pid) = pid {
        let recorded_instance = ids()
            .owner(xid)
            .filter(|&(p, _)| p == pid)
            .map(|(_, start)| start);
        let ownership = crate::foreign_toplevel_pid::umbriel_window_pid_ownership(
            pid,
            window.as_ref().map(|w| w.pid),
            recorded_instance,
            crate::proc_fs::process_instance_id,
            crate::proc_fs::is_process_live,
        );
        if let Err(error) =
            crate::foreign_toplevel_pid::verify_capture_ownership(pid, xid, ownership)
        {
            return Some(Err(error));
        }
    }
    let window_tree::Surface::Umbriel { identifier } = window?.surface else {
        return None;
    };
    Some(ext_screencopy::screenshot_toplevel(&identifier))
}

/// The compositor's own copy of an ext-listed toplevel. No crop is needed,
/// and a refused copy must not fall back to output pixels.
fn ext_toplevel_window(xid: u64, capture: Option<anyhow::Result<RgbaFrame>>) -> Outcome<RgbaFrame> {
    match capture {
        Some(capture) => capture
            .map_err(|error| {
                surface_identity_unproven(xid, format!("ext toplevel capture: {error:#}"))
            })
            .into(),
        None => Outcome::NotApplicable,
    }
}

/// Crop the display capture to the window's compositor-attested geometry,
/// failing closed before any capture when the geometry is unproven.
fn crop_attested_window(
    xid: u64,
    wayland_crop: impl FnOnce(u64) -> anyhow::Result<WaylandWindowCrop>,
    display_capture: impl FnOnce() -> anyhow::Result<CapturedImage>,
) -> anyhow::Result<RgbaFrame> {
    let crop = wayland_crop(xid)?;
    crop_to_rect(
        pixels(display_capture()?)?,
        crop.x,
        crop.y,
        crop.width,
        crop.height,
        &format!("Wayland window {xid}"),
    )
}

impl Backend {
    /// Capture window `xid` on this route. Wayland crops output pixels only
    /// when compositor metadata proves that the requested surface is
    /// currently rendered; otherwise it fails closed.
    pub(crate) fn capture_window(
        self,
        xid: u64,
        pid: Option<u32>,
    ) -> Outcome<(
        CapturedImage,
        Option<cursor_overlay::capture_exclusion::AgentOverlayCapture>,
    )> {
        let frame = match self {
            Backend::KWin => {
                if !kwin_capture::knows_window(xid) {
                    return Outcome::NotApplicable;
                }
                kwin_capture::capture(xid, pid)
                    .map_err(|error| {
                        tracing::debug!("KWin window capture refused: {error:#}");
                        if error.is::<kwin_capture::WindowMinimized>() {
                            return error;
                        }
                        surface_identity_unproven(xid, "KWin could not capture this exact window")
                    })
                    .into()
            }
            Backend::Hyprland => hyprland::capture(xid, pid)
                .map_err(|error| {
                    tracing::debug!("Hyprland target capture refused: {error:#}");
                    surface_identity_unproven(
                        xid,
                        "Hyprland target identity or toplevel export could not be verified",
                    )
                })
                .into(),
            Backend::Niri => {
                if !niri::is_session() {
                    return Outcome::NotApplicable;
                }
                niri_window_capture(xid, pid).into()
            }
            Backend::Injected => cua_compositor_capture::capture(xid, pid)
                .map_err(|error| {
                    surface_identity_unproven(xid, format!("cua-compositor: {error:#}"))
                })
                .into(),
            Backend::Gnome => {
                return Outcome::optional(
                    gnome_window_capture(xid, shell_helper::screenshot_window(xid, pid))
                        .transpose(),
                )
                .map(|bytes| (CapturedImage::Png(bytes), None))
            }
            Backend::Ext => ext_toplevel_window(xid, ext_toplevel_capture(xid, pid)),
            Backend::Wlr => crop_attested_window(xid, wayland_window_crop, || {
                crate::desktop::desktop()
                    .capture_display()
                    .map(|(image, _)| image)
            })
            .into(),
            Backend::Portal | Backend::Sway | Backend::Umbriel => Outcome::NotApplicable,
            Backend::X11 => {
                return crate::capture::screenshot_window_image_with_overlay_report(xid)
                    .map(|(image, report)| (image, Some(report)))
                    .into();
            }
        };
        frame.map(|frame| (CapturedImage::Rgba(frame), None))
    }
}

/// A verified GNOME helper is the only GNOME window route: its `CaptureWindow`
/// (API 9) snapshots the window's own actor, so a covering window never shows.
/// An older helper and a refused capture both refuse; a stage crop would show
/// whatever covers the window. `None` means no verified helper, so the caller
/// takes another route.
fn gnome_window_capture(
    xid: u64,
    capture: shell_helper::WindowCapture,
) -> Option<anyhow::Result<Vec<u8>>> {
    match capture {
        shell_helper::WindowCapture::Png(png) => Some(Ok(png)),
        shell_helper::WindowCapture::Unavailable => Some(Err(surface_identity_unproven(
            xid,
            "the GNOME helper could not capture this window (minimized, closed, \
             or the screen is locked)",
        ))),
        shell_helper::WindowCapture::HelperTooOld { api } => Some(Err(surface_identity_unproven(
            xid,
            gnome_helper_too_old_reason(api),
        ))),
        shell_helper::WindowCapture::NoHelper => None,
    }
}

fn gnome_helper_too_old_reason(api: Option<u32>) -> String {
    let loaded = match api {
        Some(api) => format!("the loaded GNOME helper is API {api}"),
        None => "the loaded GNOME helper did not report its API version".to_owned(),
    };
    format!(
        "{loaded}; window capture needs API {} or newer. Re-run the Cua Driver \
         installer, then log out and back in so GNOME Shell loads the new helper",
        shell_helper::WINDOW_CAPTURE_API_VERSION
    )
}

/// A niri display capture: only the attested wlroots screencopy, oriented by
/// the copied output's own transform. grim, ext-image-copy and the portal
/// are not tied to the attested compositor or orient differently, so niri
/// never falls back to them.
fn niri_display_capture(wanted: Option<&str>) -> anyhow::Result<niri::DisplayCapture> {
    // Read the transforms on both sides of the copy: a change in between
    // would orient the buffer with a transform it was not taken in.
    let before = niri::output_transforms()?;
    let (frame, output) = screencopy_output(wanted)?;
    let output = output.ok_or_else(|| {
        anyhow::anyhow!("niri capture needs the wl_output name (wl_output v4) of the copied output")
    })?;
    let transform = niri::output_transforms()?
        .get(&output)
        .copied()
        .ok_or_else(|| anyhow::anyhow!("niri reports no enabled output {output:?}"))?;
    if before.get(&output) != Some(&transform) {
        anyhow::bail!("the transform of niri output {output:?} changed during capture");
    }
    let pixels = orient(
        pixels(CapturedImage::Rgba(frame))?,
        transform,
        Backend::Niri,
    )?;
    Ok(niri::DisplayCapture {
        pixels,
        output,
        transform,
    })
}

/// Copy the window's own toplevel when niri offers that source. Otherwise
/// crop a settled display capture to a placed, unoverlapped window and scale
/// it to the window's logical size, the window-local coordinate frame input
/// uses. A window niri reports no place for refuses.
fn niri_window_capture(xid: u64, pid: Option<u32>) -> anyhow::Result<RgbaFrame> {
    // niri captures a toplevel directly once it ships
    // ext_foreign_toplevel_image_capture_source_manager_v1 (niri #4599,
    // merged for the release after 26.04). The toplevel identifier is the
    // IPC window id, so this is exact: it needs no window position, works
    // for tiled windows, and never changes focus.
    let size = niri::toplevel_capture_size(xid, pid)
        .map_err(|reason| surface_identity_unproven(xid, format!("niri: {reason}")))?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    match ext_screencopy::screenshot_niri_toplevel(&xid.to_string(), deadline) {
        Ok(frame) => {
            tracing::debug!(
                "niri: captured window {xid} through ext-image-copy-capture toplevel source"
            );
            return match size {
                Some(size) => fit_window(frame, size, image::imageops::FilterType::Triangle),
                None => Ok(frame),
            };
        }
        Err(error) => {
            tracing::debug!("niri toplevel capture unavailable; using geometry: {error:#}");
        }
    }
    let (output, plan) = niri::capture_window(xid, pid, niri_display_capture)
        .map_err(|reason| surface_identity_unproven(xid, format!("niri: {reason}")))?;
    let pixels = plan.pixels;
    let crop = crop_to_rect(
        output,
        pixels.x,
        pixels.y,
        pixels.width,
        pixels.height,
        &format!("niri window {xid}"),
    )?;
    fit_window(
        crop,
        (plan.width, plan.height),
        image::imageops::FilterType::Triangle,
    )
}

/// Window-local coordinates are logical. A compositor may supply physical
/// pixels at a fractional scale. Resample once, before any image encoding.
fn fit_window(
    frame: RgbaFrame,
    (width, height): (u32, u32),
    filter: image::imageops::FilterType,
) -> anyhow::Result<RgbaFrame> {
    if (width, height) == (frame.width, frame.height) {
        return Ok(frame);
    }
    shm::packed_len(width, height)?;
    let pixels = pixels(CapturedImage::Rgba(frame))?;
    Ok(rgba_frame(image::imageops::resize(
        &pixels, width, height, filter,
    )))
}

fn crop_to_rect(
    image: image::RgbaImage,
    rect_x: i32,
    rect_y: i32,
    rect_width: u32,
    rect_height: u32,
    label: &str,
) -> anyhow::Result<RgbaFrame> {
    let (image_width, image_height) = image.dimensions();
    let x = rect_x.max(0) as u32;
    let y = rect_y.max(0) as u32;
    if x >= image_width || y >= image_height {
        anyhow::bail!(
            "{label} origin ({x},{y}) is outside captured output {image_width}x{image_height}"
        );
    }
    let width = rect_width.min(image_width - x);
    let height = rect_height.min(image_height - y);
    if width == 0 || height == 0 {
        anyhow::bail!("{label} has empty capture geometry");
    }
    Ok(rgba_frame(if (width, height) == image.dimensions() {
        image
    } else {
        image::imageops::crop_imm(&image, x, y, width, height).to_image()
    }))
}

impl Backend {
    pub(crate) fn compose_display(self, frame: &DesktopFrame) -> anyhow::Result<CapturedImage> {
        let canvas = frame.compose(|output| match self {
            Self::Hyprland => hyprland::capture_output(&output.name),
            Self::Niri => Ok(niri_display_capture(Some(&output.name))?.pixels),
            Self::Umbriel => pixels(CapturedImage::Rgba(
                screencopy_output(Some(&output.name))?.0,
            )),
            _ => anyhow::bail!("{self:?} does not capture individual outputs"),
        })?;
        Ok(CapturedImage::Rgba(rgba_frame(canvas)))
    }

    pub(crate) fn capture_display(
        self,
    ) -> Outcome<(CapturedImage, crate::capture::DisplayCoverage)> {
        let image = match self {
            Self::Niri if niri::is_session() => niri_display_capture(None)
                .map(|c| CapturedImage::Rgba(rgba_frame(c.pixels)))
                .into(),
            Self::Hyprland if hyprland::is_session() => {
                Outcome::optional(hyprland::composite_desktop_capture().transpose())
            }
            Self::Gnome => Outcome::optional(
                checked_shell_helper_capture(
                    shell_helper::available(),
                    shell_helper::screenshot_display,
                )
                .transpose(),
            )
            .map(CapturedImage::Png),
            Self::KWin => kwin_workspace_capture(
                kwin_capture::may_be_session(),
                kwin_access::allowed,
                kwin_capture::capture_workspace,
            )
            .map_or(Outcome::NotApplicable, |frame| {
                Outcome::Done(CapturedImage::Rgba(frame))
            }),
            Self::Wlr | Self::Ext => {
                let frame = if self == Self::Wlr {
                    capture_output()
                } else {
                    ext_screencopy::capture_output().map(CapturedImage::Rgba)
                };
                match frame {
                    Ok(image) => orient_display(image).into(),
                    Err(error) => {
                        tracing::debug!(adapter=?self, %error, "output copy unavailable");
                        Outcome::NotApplicable
                    }
                }
            }
            Self::Portal => Outcome::optional(portal_screenshot::screenshot_via_portal())
                .map(CapturedImage::Png),
            Self::X11 => return crate::capture::screenshot_display_x11().into(),
            _ => Outcome::NotApplicable,
        };
        image.map(|image| (image, crate::capture::DisplayCoverage::Screen))
    }
}

/// Logical size of an output whose native mode is `mode` under wl_output
/// `transform`: quarter turns (odd transforms) swap the axes.
pub(crate) fn logical_output_size(mode: (u32, u32), transform: u32) -> (u32, u32) {
    if transform % 2 == 1 {
        (mode.1, mode.0)
    } else {
        mode
    }
}

/// Rotate physical output pixels into logical layout orientation. Nested
/// niri additionally supports pure horizontal and vertical flips.
fn orient(
    image: image::RgbaImage,
    transform: u32,
    backend: Backend,
) -> anyhow::Result<image::RgbaImage> {
    use image::imageops::*;
    Ok(match transform {
        0 => image,
        1 => rotate90(&image),
        2 => rotate180(&image),
        3 => rotate270(&image),
        4 if backend == Backend::Niri => flip_horizontal(&image),
        6 if backend == Backend::Niri => flip_vertical(&image),
        other if backend == Backend::Niri => {
            anyhow::bail!("niri output transform {other} is not supported for capture")
        }
        other => anyhow::bail!("flipped output transform {other} is not supported"),
    })
}

fn orient_display(image: CapturedImage) -> anyhow::Result<CapturedImage> {
    if !hyprland::is_session() {
        return Ok(image);
    }
    let transform = hyprland::single_output_transform()?;
    if transform == 0 {
        return Ok(image);
    }
    let image = orient(pixels(image)?, transform, Backend::Hyprland)?;
    Ok(CapturedImage::Rgba(rgba_frame(image)))
}

fn checked_shell_helper_capture(
    available: bool,
    capture: impl FnOnce() -> Option<Vec<u8>>,
) -> Option<anyhow::Result<Vec<u8>>> {
    available
        .then(|| capture().ok_or_else(|| anyhow::anyhow!("GNOME compositor helper capture failed")))
}

/// The KWin tier. It never runs past the operator's switch, which also keeps a
/// saved portal Deny: ScreenShot2 doesn't ask the portal, so skipping the switch
/// would capture a desktop the user refused. A failure falls through to the
/// tiers below.
fn kwin_workspace_capture<T>(
    may_be_kwin: bool,
    allowed: impl FnOnce() -> bool,
    capture: impl FnOnce() -> anyhow::Result<T>,
) -> Option<T> {
    if !may_be_kwin || !allowed() {
        return None;
    }
    capture()
        .inspect_err(|e| tracing::debug!("KWin workspace capture unavailable: {e:#}"))
        .ok()
}

// ── Input session helper ─────────────────────────────────────────────────────

/// Sentinel substring carried by the `open_vptr_session` error when the
/// compositor exposes no `zwlr_virtual_pointer_manager_v1` (KWin/Plasma,
/// Mutter/GNOME). The input dispatch matches on this to decide whether the
/// libei/portal fallback ([`libei`]) can recover the call. Kept as a string
/// marker (rather than a typed error) so the existing `anyhow::Result`
/// signatures of every input fn are unchanged. See #1982.
pub const NO_VPTR_MARKER: &str = "no-zwlr-virtual-pointer";

/// True when `err` is the "compositor has no wlroots virtual-pointer" failure
/// from [`open_vptr_session`] — i.e. the point where a non-wlroots compositor
/// needs the libei fallback rather than a hard error.
fn is_no_vptr(err: &anyhow::Error) -> bool {
    err.to_string().contains(NO_VPTR_MARKER)
}

/// Run the wlroots virtual-pointer closure `f`; if it fails specifically
/// because the compositor exposes no `zwlr_virtual_pointer_manager_v1` and this
/// binary carries the `portal-input` feature, run the libei `fallback` instead.
/// Any other wlroots error (and the no-vptr error in a build without the
/// feature) propagates unchanged. This is the single seam through which #1982's
/// KDE/GNOME input recovery flows.
fn with_libei_fallback<T>(
    f: impl FnOnce() -> anyhow::Result<T>,
    #[cfg(feature = "portal-input")] fallback: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    libei_recovery(
        niri::is_session(),
        f,
        #[cfg(feature = "portal-input")]
        fallback,
    )
}

/// [`with_libei_fallback`] for a session known to be (or not be) niri.
/// libei finds its own EIS socket or portal, which nothing ties to the
/// attested niri, so under niri the failure is refused instead.
fn libei_recovery<T>(
    on_niri: bool,
    f: impl FnOnce() -> anyhow::Result<T>,
    #[cfg(feature = "portal-input")] fallback: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    match virtual_pointer_outcome(on_niri, f()) {
        Outcome::Done(value) => Ok(value),
        Outcome::Refused(error) => Err(error),
        #[cfg(feature = "portal-input")]
        Outcome::NotApplicable => fallback(),
        #[cfg(not(feature = "portal-input"))]
        Outcome::NotApplicable => unreachable!("no virtual-pointer fallback compiled in"),
    }
}

/// A virtual-pointer result as a route outcome: a compositor without the
/// virtual pointer passes on to libei in a `portal-input` build, and is
/// refused under niri or without the feature.
fn virtual_pointer_outcome<T>(on_niri: bool, result: anyhow::Result<T>) -> Outcome<T> {
    match result {
        Err(e) if on_niri && is_no_vptr(&e) => Outcome::Refused(niri_refuses_libei(e.to_string())),
        #[cfg(feature = "portal-input")]
        Err(e) if is_no_vptr(&e) => {
            tracing::info!(
                "wlroots virtual-pointer unavailable ({e}); falling back to libei/portal"
            );
            Outcome::NotApplicable
        }
        result => result.into(),
    }
}

/// Live virtual-pointer session: connection + queue + the bound objects every
/// pointer op (click, scroll, drag) needs. Returned by [`open_vptr_session`].
pub struct VptrSession {
    pub conn: Connection,
    queue: wayland_client::EventQueue<State>,
    state: State,
    pub seat: WlSeat,
    pub vptr: ZwlrVirtualPointerV1,
    /// `motion_absolute` extent, in the same frame as caller coordinates.
    /// See [`virtual_pointer_space`].
    pub output_w: u32,
    pub output_h: u32,
    /// Layout position of pointer-space (0, 0). Callers pass layout
    /// coordinates; [`VptrSession::abs`] converts them for `motion_absolute`.
    pub origin_x: i32,
    pub origin_y: i32,
    /// On niri, the deadline every round trip is bounded by.
    deadline: Option<std::time::Instant>,
    /// Buttons pressed and not released yet: dropping the session releases
    /// them, whatever stopped the action.
    held: Vec<u32>,
    /// Destroyed by [`VptrSession::finish`], or handed on by
    /// [`VptrSession::keep`].
    done: bool,
}

impl VptrSession {
    /// Wait until the compositor has handled every request sent so far.
    fn sync(&mut self) -> anyhow::Result<()> {
        sync_by(&self.conn, &mut self.queue, &mut self.state, self.deadline)
    }

    /// Send pointer events, unless the tool call this action serves is over
    /// (see [`crate::input::action`]), then wait for the compositor.
    fn send(
        &mut self,
        req: Request<'_>,
        events: impl FnOnce(&ZwlrVirtualPointerV1),
    ) -> anyhow::Result<()> {
        let (conn, vptr) = (&self.conn, &self.vptr);
        req.admit(|| {
            events(vptr);
            vptr.frame();
            conn.flush()
        })??;
        self.sync()
    }

    fn motion(&mut self, req: Request<'_>, px: u32, py: u32) -> anyhow::Result<()> {
        let (w, h) = (self.output_w, self.output_h);
        self.send(req, |vptr| {
            vptr.motion_absolute(event_time_ms(), px, py, w, h)
        })
    }

    fn press(&mut self, req: Request<'_>, button: u32) -> anyhow::Result<()> {
        let (conn, vptr) = (&self.conn, &self.vptr);
        req.admit(|| {
            vptr.button(event_time_ms(), button, ButtonState::Pressed);
            vptr.frame();
            conn.flush()
        })??;
        self.held.push(button);
        self.sync()
    }

    /// Release `button`. Cleanup: it goes out even once the call is over.
    fn release(&mut self, button: u32) -> anyhow::Result<()> {
        self.held.retain(|held| *held != button);
        self.vptr
            .button(event_time_ms(), button, ButtonState::Released);
        self.vptr.frame();
        self.sync()
    }

    /// Destroy the virtual pointer once the action is complete.
    fn finish(mut self) -> anyhow::Result<()> {
        self.done = true;
        self.vptr.destroy();
        self.sync()
    }

    /// Layout point -> clamped `motion_absolute` coordinates.
    pub fn abs(&self, x: i32, y: i32) -> (u32, u32) {
        pointer_abs(
            self.origin_x,
            self.origin_y,
            self.output_w,
            self.output_h,
            x,
            y,
        )
    }
}

pub(crate) fn pointer_abs(
    origin_x: i32,
    origin_y: i32,
    w: u32,
    h: u32,
    x: i32,
    y: i32,
) -> (u32, u32) {
    (
        x.saturating_sub(origin_x)
            .clamp(0, (w as i32).saturating_sub(1)) as u32,
        y.saturating_sub(origin_y)
            .clamp(0, (h as i32).saturating_sub(1)) as u32,
    )
}

/// Whether `motion_absolute` reaches layout point `(x, y)` itself rather
/// than a point [`pointer_abs`] clamped it to.
fn pointer_reaches(origin_x: i32, origin_y: i32, w: u32, h: u32, x: i32, y: i32) -> bool {
    let (px, py) = pointer_abs(origin_x, origin_y, w, h, x, y);
    (origin_x + px as i32, origin_y + py as i32) == (x, y)
}

/// How one desktop-scope action is addressed: desktop-frame points (from
/// `get_desktop_state`) convert to layout coordinates, and the virtual pointer
/// is sized, from a single compositor snapshot. Compositors without an adapter
/// keep the frame at the layout origin and the pointer on the output's own mode.
#[derive(Clone, Debug, Default)]
pub struct DesktopInputSpace {
    snapshot: Option<DesktopSnapshot>,
    kwin_distorted: Option<logical_layout::DistortedCapture>,
}

impl DesktopInputSpace {
    pub fn current() -> anyhow::Result<Self> {
        let snapshot = match ipc_layout_backend() {
            Some(Backend::Hyprland) => hyprland::desktop_snapshot()?,
            Some(Backend::Niri) => niri::desktop_snapshot()?,
            Some(Backend::Umbriel) => umbriel_ipc::desktop_snapshot()?,
            _ => {
                let Some(layout) = logical_desktop_layout()? else {
                    return Ok(Self::default());
                };
                return Ok(Self {
                    snapshot: Some(DesktopSnapshot {
                        frame: layout.frame,
                        pointer: None,
                    }),
                    kwin_distorted: layout.distorted,
                });
            }
        };
        Ok(Self {
            snapshot: Some(snapshot),
            kwin_distorted: None,
        })
    }

    /// Layout coordinates of a desktop-frame point.
    pub fn to_layout(&self, x: i32, y: i32) -> (i32, i32) {
        self.snapshot
            .as_ref()
            .map_or((x, y), |snapshot| snapshot.frame.to_layout(x, y))
    }

    /// Layout coordinates of a desktop-frame point that input may target.
    /// On a multi-monitor frame a point in a gap or on an output in standby
    /// is refused rather than left for the compositor to move to another
    /// output edge. A single output keeps the existing edge clamping.
    pub fn input_layout(&self, x: i32, y: i32) -> anyhow::Result<(i32, i32)> {
        let Some(snapshot) = self.snapshot.as_ref() else {
            return Ok((x, y));
        };
        let (layout_x, layout_y) = snapshot.frame.to_layout(x, y);
        anyhow::ensure!(
            snapshot.frame.outputs.len() <= 1
                || snapshot.frame.output_contains_layout(layout_x, layout_y),
            "desktop point ({x}, {y}) is not on a powered monitor in the current layout; call get_desktop_state again"
        );
        if let Some(distorted) = &self.kwin_distorted {
            distorted.admit(&snapshot.frame, (x, y), (layout_x, layout_y))?;
        }
        Ok((layout_x, layout_y))
    }
}

#[cfg(test)]
mod desktop_input_space_tests {
    use super::*;

    fn space() -> DesktopInputSpace {
        DesktopInputSpace {
            snapshot: Some(DesktopSnapshot {
                frame: DesktopFrame {
                    x: 100,
                    y: 50,
                    width: 250,
                    height: 100,
                    scale: 1.0,
                    outputs: vec![
                        frame::FrameOutput {
                            scale: 1.,
                            name: "DP-1".into(),
                            x: 100,
                            y: 50,
                            width: 100,
                            height: 100,
                        },
                        frame::FrameOutput {
                            scale: 1.,
                            name: "DP-2".into(),
                            x: 250,
                            y: 50,
                            width: 100,
                            height: 100,
                        },
                    ],
                },
                pointer: None,
            }),
            kwin_distorted: None,
        }
    }

    #[test]
    fn multi_output_frame_adds_the_frame_origin_and_refuses_a_gap() {
        let space = space();
        assert_eq!(space.to_layout(0, 0), (100, 50));
        assert_eq!(space.input_layout(10, 10).unwrap(), (110, 60));
        assert_eq!(space.input_layout(160, 10).unwrap(), (260, 60));
        assert!(
            space.input_layout(125, 10).is_err(),
            "layout (225, 60) is between two outputs"
        );
    }
}

impl VptrSession {
    /// Puts the pointer at output pixel `(px, py)` so the compositor picks
    /// the surface under it. A `motion_absolute` to where the pointer already
    /// is carries no motion, and Hyprland re-picks pointer focus only on
    /// motion: a window mapped under a stationary pointer (a terminal opened
    /// from the keyboard) never got the wheel or the button that followed.
    /// Approaching from the next pixel always moves the pointer.
    fn point_at(&mut self, req: Request<'_>, px: u32, py: u32) -> anyhow::Result<()> {
        self.motion(req, approach_pixel(px, self.output_w), py)?;
        self.motion(req, px, py)
    }
}

impl Drop for VptrSession {
    /// An action that stopped early still releases what it pressed, on a
    /// short deadline of its own on niri.
    fn drop(&mut self) {
        if self.done {
            return;
        }
        for button in std::mem::take(&mut self.held) {
            self.vptr
                .button(event_time_ms(), button, ButtonState::Released);
            self.vptr.frame();
        }
        self.vptr.destroy();
        let _ = match self.deadline {
            Some(_) => bounded_roundtrip(
                &self.conn,
                &mut self.queue,
                &mut self.state,
                std::time::Instant::now() + crate::interaction::CLEANUP_CAP,
            ),
            None => self.conn.flush().map_err(Into::into),
        };
    }
}

/// A pixel next to `px` on an output `extent` pixels wide.
fn approach_pixel(px: u32, extent: u32) -> u32 {
    if px > 0 {
        px - 1
    } else {
        (px + 1).min(extent.saturating_sub(1))
    }
}

/// The three IPC compositors resolve output names and origins themselves.
/// Mutter and KWin expose logical rectangles through xdg-output.
fn ipc_layout_backend() -> Option<Backend> {
    if !is_wayland() {
        return None;
    }
    if hyprland::is_session() {
        Some(Backend::Hyprland)
    } else if niri::is_session() {
        Some(Backend::Niri)
    } else if umbriel_ipc::is_session() {
        Some(Backend::Umbriel)
    } else {
        None
    }
}

pub(crate) fn desktop_layout() -> anyhow::Result<Option<logical_layout::DesktopLayout>> {
    match ipc_layout()? {
        None if is_wayland() => logical_layout::desktop_layout(),
        layout => Ok(layout),
    }
}

pub(crate) fn ipc_layout() -> anyhow::Result<Option<logical_layout::DesktopLayout>> {
    let Some(backend) = ipc_layout_backend() else {
        return Ok(None);
    };
    let (frame, composite) = match backend {
        Backend::Hyprland => {
            let plan = hyprland::desktop_capture_plan()?;
            (plan.frame, plan.composite)
        }
        Backend::Niri => {
            let frame = niri::desktop_snapshot()?.frame;
            let composite = frame.outputs.len() > 1;
            (frame, composite)
        }
        Backend::Umbriel => (umbriel_ipc::desktop_snapshot()?.frame, true),
        _ => return Ok(None),
    };
    Ok(Some(logical_layout::DesktopLayout {
        backend,
        frame,
        composite,
        distorted: None,
    }))
}

fn logical_desktop_layout() -> anyhow::Result<Option<logical_layout::DesktopLayout>> {
    if !is_wayland() || ipc_layout_backend().is_some() {
        return Ok(None);
    }
    logical_layout::desktop_layout()
}

pub(crate) fn screen_report() -> anyhow::Result<Option<(DesktopFrame, serde_json::Value)>> {
    let report = match ipc_layout_backend() {
        Some(Backend::Hyprland) => hyprland::screen_report()?,
        Some(Backend::Niri) => niri::screen_report()?,
        Some(Backend::Umbriel) => umbriel_ipc::screen_report()?,
        _ if is_wayland() => return logical_layout::screen_report(),
        _ => return Ok(None),
    };
    Ok(Some(report))
}

/// Pointer space for `zwlr_virtual_pointer_v1::motion_absolute`, as
/// `(origin_x, origin_y, extent_w, extent_h)`. The compositor maps
/// `x / x_extent` onto its logical layout, so the extent must be in the
/// caller's coordinate frame. Hyprland maps absolute motion across the
/// bounding box of every enabled output's logical rectangle, not just the
/// first `wl_output`; a scaled output's `wl_output` mode is physical and
/// would land every motion at `1 / scale` of its target. Hyprland qualifies
/// every valid `wl_output` transform (`0..=7`) and fails closed on invalid
/// monitor geometry rather than falling back to a single `wl_output` mode.
fn virtual_pointer_space(output_mode: (u32, u32)) -> anyhow::Result<(i32, i32, u32, u32)> {
    let layout = match ipc_layout_backend() {
        Some(Backend::Hyprland) => hyprland::pointer_space()?,
        Some(Backend::Niri) => Some(niri::pointer_space()?),
        Some(Backend::Umbriel) => Some(umbriel_ipc::pointer_space()?),
        _ => None,
    };
    Ok(select_virtual_pointer_space(output_mode, layout))
}

fn select_virtual_pointer_space(
    output_mode: (u32, u32),
    compositor_layout: Option<(i32, i32, u32, u32)>,
) -> (i32, i32, u32, u32) {
    let (x, y, width, height) = compositor_layout.unwrap_or((0, 0, output_mode.0, output_mode.1));
    (x, y, width.max(1), height.max(1))
}

/// Bind manager + seat + virtual-pointer + first output, optionally activate a
/// foreign-toplevel by `window_id` so the synthesised events land on it, and
/// return the live session that scroll / drag / click reuse. Wayland forbids a
/// client from knowing another window's on-screen geometry, so we drive every
/// pointer event in *output* coordinates and rely on the activated toplevel
/// covering the centre.
pub fn open_vptr_session(activate_window_id: Option<u64>) -> anyhow::Result<VptrSession> {
    open_vptr_session_in(crate::input::Request::default(), activate_window_id, None)
}

/// [`open_vptr_session`] sized from `snapshot` when a desktop action was
/// addressed in one.
fn open_vptr_session_in(
    req: Request<'_>,
    activate_window_id: Option<u64>,
    snapshot: Option<&DesktopSnapshot>,
) -> anyhow::Result<VptrSession> {
    let niri = niri::is_session();
    let conn = wayland_connection(niri)?;
    open_vptr_session_on(req, conn, niri, activate_window_id, snapshot)
}

fn open_vptr_session_on(
    req: Request<'_>,
    conn: Connection,
    niri: bool,
    activate_window_id: Option<u64>,
    snapshot: Option<&DesktopSnapshot>,
) -> anyhow::Result<VptrSession> {
    // A niri window is activated by the pointer gate, once the action is
    // admitted; its id never reaches the foreign-toplevel match below.
    let deadline = niri.then(|| {
        req.action.map_or_else(
            || std::time::Instant::now() + NIRI_POINTER_TIMEOUT,
            |action| action.deadline(),
        )
    });
    let mut queue = conn.new_event_queue::<State>();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());

    let mut state = State::default();
    for _ in 0..5 {
        sync_by(&conn, &mut queue, &mut state, deadline)?;
    }

    // Evaluate the virtual-pointer / NO_VPTR_MARKER path FIRST: on compositors
    // that expose neither zwlr_virtual_pointer nor zwlr_foreign_toplevel
    // (KWin/Plasma, Mutter/GNOME) we must surface the marker so
    // `with_libei_fallback` re-routes through libei/portal. Requiring
    // foreign-toplevel up front would mask the marker and leave the libei
    // fallback dead. See #1982.
    // KWin's input gate sees only libei input, so the virtual pointer stands
    // down while one is armed.
    let vptr_manager = state.vptr_manager.clone().filter(|_| req.gate.is_none());
    let mgr = vptr_manager.ok_or_else(|| {
        if PORTAL_INPUT_ENABLED {
            // The caller (via `with_libei_fallback`) recognises NO_VPTR_MARKER
            // and re-routes the op through the libei/portal backend, which DOES
            // reach KWin/Plasma and Mutter/GNOME. Keep the marker in the text.
            anyhow::anyhow!(
                "compositor does not expose zwlr_virtual_pointer_manager_v1 \
                 ({NO_VPTR_MARKER})"
            )
        } else {
            // KWin/Plasma and Mutter/GNOME don't implement zwlr_virtual_pointer,
            // and this build has no libei/portal fallback — so input has no
            // backend at all rather than silently no-op'ing. The marker still
            // lets the dispatch layer classify the failure uniformly. See #1982.
            anyhow::anyhow!(
                "no input backend for this compositor ({NO_VPTR_MARKER}): it \
                 exposes no zwlr_virtual_pointer_manager_v1 and this build was \
                 compiled without libei/portal support (#1982). Use the \
                 portal-enabled Linux build for input on KDE Plasma / GNOME, or \
                 a wlroots compositor (sway, labwc, hyprland)."
            )
        }
    })?;

    let umbriel = umbriel_ipc::is_session();
    // foreign-toplevel is only needed to activate a specific window before
    // synthesising input; require it only when a caller actually asks for that.
    if activate_window_id.is_some() && !niri && !umbriel && state.manager.is_none() {
        anyhow::bail!("compositor does not expose zwlr_foreign_toplevel_manager_v1");
    }

    let seat = state.seats.selected().ok_or_else(|| {
        anyhow::anyhow!("compositor exposed no wl_seat for virtual-pointer input")
    })?;

    if let Some(id) = activate_window_id.filter(|_| !niri) {
        if umbriel {
            umbriel_ipc::activate(id, None)?;
        } else {
            let handle = matching_handle(&state, id)
                .ok_or_else(|| anyhow::anyhow!("no native Wayland toplevel for window_id {id}"))?;
            handle.activate(&seat);
            sync_by(&conn, &mut queue, &mut state, deadline)?;
        }
    }

    let vptr = mgr.create_virtual_pointer(Some(&seat), &qh, ());
    let (origin_x, origin_y, output_w, output_h) = match snapshot {
        Some(snapshot) => {
            select_virtual_pointer_space((state.output_w, state.output_h), snapshot.pointer)
        }
        None => virtual_pointer_space((state.output_w, state.output_h))?,
    };
    Ok(VptrSession {
        conn,
        queue,
        state,
        seat,
        vptr,
        output_w,
        output_h,
        origin_x,
        origin_y,
        deadline,
        held: Vec::new(),
        done: false,
    })
}

/// KWin's portal/libei input goes to whatever holds focus when it lands, so a
/// KWin handle takes input only through the KWin helper's input gate
/// ([`kwin_gate`]). Refused up front when the gate is missing, before a libei
/// fallback could ask for portal consent on a doomed call.
pub(crate) fn refuse_kwin_input(window_id: u64) -> anyhow::Result<()> {
    if kwin_capture::knows_window(window_id) && !kwin_gate::ready(window_id) {
        return Err(kwin_gate::unavailable(window_id));
    }
    Ok(())
}

/// Whether `window_id` is a KWin handle, which takes input only in the
/// foreground and only through the input gate.
pub(crate) fn is_kwin_window(window_id: u64) -> bool {
    kwin_capture::knows_window(window_id)
}

/// Run `body`, the input for `window`, with KWin's input gate armed for it
/// when it is a KWin handle: then the input reaches that window or nothing.
fn kwin_bound<T>(
    req: Request<'_>,
    window: Option<u64>,
    body: impl FnOnce(Request<'_>) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    match window {
        Some(window_id) if kwin_capture::knows_window(window_id) => {
            kwin_gate::gated(req, window_id, body)
        }
        _ => body(req),
    }
}

fn no_input_activation(window_id: u64) -> anyhow::Error {
    let base = format!(
        "foreground_unavailable: this Wayland compositor does not expose a verified, \
         target-addressable activation adapter for window {window_id}; refusing global \
         input because it could affect the wrong application"
    );
    let hint = kwin_capture::is_confirmed_session()
        .then(kwin_access::input_refusal_hint)
        .flatten();
    anyhow::anyhow!(
        "{}",
        crate::kwin_registration::append_hint(&base, hint.as_deref())
    )
}

/// Bring one exact window forward for its own sake: `bring_to_front`, and a menu
/// path fired through AT-SPI. No global input follows, so KWin's activation
/// needs no input gate here, unlike [`activate_window_for_input_target`].
pub fn activate_window(window_id: u64, target_pid: Option<u32>) -> anyhow::Result<()> {
    if kwin_capture::knows_window(window_id) {
        return kwin_capture::activate(window_id, target_pid);
    }
    activate_window_for_input_target(crate::input::Request::default(), window_id, target_pid)
}

/// Focus and raise a specific native Wayland toplevel before focus-bound
/// keyboard or portal/libei input. wlroots exposes an activation request on its
/// foreign-toplevel protocol; GNOME uses the bundled compositor helper. Other
/// compositors must refuse until they provide an equally target-addressable
/// adapter, because global injection without this gate can affect the wrong app.
pub fn activate_window_for_input(req: Request<'_>, window_id: u64) -> anyhow::Result<()> {
    let pid = crate::atspi::list_windows(None)
        .into_iter()
        .find(|window| window.xid == window_id)
        .and_then(|window| window.pid);
    activate_window_for_input_target(req, window_id, pid)
}

/// Activate a Wayland target with an explicit process identity when available.
/// The bundled compositor does not depend on connection-local Wayland object
/// ids: its control protocol resolves the one mapped toplevel owned by `pid`.
pub fn activate_window_for_input_target(
    req: Request<'_>,
    window_id: u64,
    target_pid: Option<u32>,
) -> anyhow::Result<()> {
    if kwin_capture::knows_window(window_id) {
        // Only under the window's own input gate, which holds back whatever
        // would reach another window if focus moves again.
        return kwin_gate::activate_for_input(req, window_id, target_pid);
    }
    if is_wayland() && hyprland::is_session() {
        // A full compositor address must never enter the generic protocol-id
        // or title-matching route. This observation-only adapter can attest an
        // already-active target, but cannot switch focus to a different one.
        if hyprland::target_is_active(window_id, target_pid)? {
            return Ok(());
        }
        anyhow::bail!("foreground_unavailable: exact-address Hyprland activation is not implemented; refusing title-based activation");
    }
    if niri::is_session() {
        // A niri id never enters the foreign-toplevel title route: focus the
        // exact window and read the focus back.
        return niri::activate(req, window_id, target_pid);
    }
    if umbriel_ipc::is_session() {
        return umbriel_ipc::activate(window_id, target_pid);
    }
    if is_inject_mode() {
        let pid = target_pid.ok_or_else(|| {
            anyhow::anyhow!(
                "foreground_unavailable: cua-compositor activation requires a verified target pid"
            )
        })?;
        inject_send(req, &[format!("f {pid}")])?;
        req.pause(std::time::Duration::from_millis(60));
        return Ok(());
    }

    let conn = Connection::connect_to_env()?;
    let mut queue = conn.new_event_queue::<State>();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());
    let mut state = State::default();
    queue.roundtrip(&mut state)?;
    for _ in 0..4 {
        queue.roundtrip(&mut state)?;
    }

    if let (Some(_), Some(seat), Some(handle)) = (
        state.manager.as_ref(),
        state.seats.selected(),
        matching_handle(&state, window_id),
    ) {
        let protocol_id = handle.id().protocol_id();
        handle.activate(&seat);
        let deadline = req.deadline(std::time::Duration::from_millis(500));
        let activated = crate::interaction::confirm(deadline, |_| {
            queue.roundtrip(&mut state)?;
            anyhow::Ok(
                state
                    .toplevels
                    .get(&protocol_id)
                    .is_some_and(|toplevel| toplevel.activated),
            )
        })?;
        if activated {
            return Ok(());
        }
    }

    if shell_helper::activate_window(window_id) {
        req.pause(std::time::Duration::from_millis(60));
        return Ok(());
    }

    Err(no_input_activation(window_id))
}

fn wlr_roundtrip(
    connection: &Connection,
    queue: &mut wayland_client::EventQueue<State>,
    state: &mut State,
    deadline: std::time::Instant,
) -> anyhow::Result<()> {
    bounded_roundtrip(connection, queue, state, deadline).map_err(|error| {
        if error.is::<RoundTripTimedOut>() {
            anyhow::anyhow!(
                "foreground_unavailable: Wayland compositor did not answer a round trip in time"
            )
        } else {
            anyhow::anyhow!("foreground_unavailable: {error:#}")
        }
    })
}

fn snapshot_toplevels(state: &State) -> Vec<crate::wlr_foreign_toplevel::LiveToplevel> {
    state
        .toplevels
        .iter()
        .map(
            |(&protocol_id, tl)| crate::wlr_foreign_toplevel::LiveToplevel {
                protocol_id,
                title: tl.title.clone(),
                app_id: tl.app_id.clone(),
                activated: tl.activated,
                closed: tl.closed,
            },
        )
        .collect()
}

fn wlr_windows_from_state(state: &State) -> Vec<WindowInfo> {
    let mut out = Vec::new();
    for (&id, tl) in &state.toplevels {
        if tl.closed {
            continue;
        }
        let title = if tl.app_id.is_empty() {
            tl.title.clone()
        } else {
            format!("{} [{}]", tl.title, tl.app_id)
        };
        out.push(WindowInfo {
            xid: u64::from(id),
            pid: None,
            app_name: tl.app_id.clone(),
            title,
            is_on_screen: true,
            z_index: None,
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        });
    }
    out
}

fn cached_wlr_identity(id: u64) -> Option<crate::wlr_foreign_toplevel::TargetIdentity> {
    ids()
        .label(id)
        .map(|cached| crate::wlr_foreign_toplevel::TargetIdentity {
            title: cached.title,
            app_id: cached.app_id,
            app_id_exact: true,
        })
}

fn atspi_wlr_identity(
    pid: u32,
    id: u64,
    atspi_windows: &[WindowInfo],
) -> Option<crate::wlr_foreign_toplevel::TargetIdentity> {
    atspi_windows
        .iter()
        .find(|window| {
            window.pid == Some(pid) && (window.xid == id || u64::from(window.xid as u32) == id)
        })
        .map(|window| crate::wlr_foreign_toplevel::TargetIdentity {
            title: window.title.clone(),
            app_id: window.app_name.clone(),
            app_id_exact: false,
        })
}

fn refresh_wlr_registry(state: &State, window_id: u64, atspi_windows: &[WindowInfo]) {
    let mut enriched = enrich_native_windows(wlr_windows_from_state(state), atspi_windows, false);
    if !is_inject_mode()
        && enriched
            .iter()
            .any(|w| w.pid.is_none() && !w.app_name.trim().is_empty())
    {
        ext_toplevel::correlate_unmatched_wlr_windows(&mut enriched, Some(atspi_windows));
    }
    let mut to_remember = Vec::new();
    for window in enriched {
        let live_title = undecorated_native_title(&window);
        let known = ids().label(window.xid);
        let conflicts = known.as_ref().is_some_and(|prior| {
            crate::wlr_foreign_toplevel::identity_conflicts(
                &prior.title,
                &prior.app_id,
                live_title,
                &window.app_name,
            )
        });
        if conflicts {
            continue;
        }
        if known.is_none() {
            ids().name(window.xid, live_title, &window.app_name);
        }
        to_remember.push(window);
    }
    remember_listed_windows(&to_remember, None);

    let is_live_wlr_id = u32::try_from(window_id).is_ok_and(|id| state.toplevels.contains_key(&id));
    if !is_live_wlr_id {
        let ext_matched = ext_capture_listing().is_some_and(|ext_windows| {
            let matched = ext_windows.iter().any(|window| window.xid == window_id);
            remember_listed_windows(&ext_windows, None);
            matched
        });
        if !ext_matched {
            let matching: Vec<WindowInfo> = atspi_windows
                .iter()
                .filter(|window| window.xid == window_id)
                .cloned()
                .collect();
            remember_listed_windows(&matching, None);
        }
    }
}

enum ConfirmOutcome {
    Confirmed,
    TimedOut,
    Closed,
}

/// Live `zwlr_foreign_toplevel_manager_v1` connection held across one
/// [`crate::interaction::with_target_foreground`] transaction on a generic
/// wlroots compositor (such as `labwc`) with no dedicated IPC adapter.
///
/// Keeping a single connection alive keeps the server-assigned `protocol_id`s
/// for both the target and previously active toplevels valid from save through
/// restore without relying on cross-connection title lookups.
pub(crate) struct ForeignToplevelSession {
    conn: Connection,
    queue: wayland_client::EventQueue<State>,
    state: State,
    seat: WlSeat,
    target_protocol_id: u32,
    target_pid: u32,
    target_window_id: u64,
}

impl ForeignToplevelSession {
    /// Open a session and resolve `(pid, window_id)` when the compositor
    /// advertises `zwlr_foreign_toplevel_manager_v1`.
    ///
    /// Returns `Ok(None)` when the protocol is absent so callers keep the
    /// standard no-adapter refusal. Returns `Err` with a
    /// `foreground_unavailable:` prefix when the protocol is present but the
    /// display is unreachable, no seat is exposed, PID ownership cannot be
    /// verified, or the target is missing/ambiguous.
    pub(crate) fn open(
        pid: u32,
        window_id: u64,
        deadline: std::time::Instant,
    ) -> anyhow::Result<Option<Self>> {
        use crate::wlr_foreign_toplevel::{
            format_resolve_error, resolve_target, verify_pid_ownership, PidOwnership,
        };

        let conn = Connection::connect_to_env().map_err(|error| {
            anyhow::anyhow!(
                "foreground_unavailable: could not connect to Wayland display to activate window \
                 {window_id} for pid {pid}: {error}; no input was sent"
            )
        })?;
        let mut queue = conn.new_event_queue::<State>();
        let qh = queue.handle();
        conn.display().get_registry(&qh, ());
        let mut state = State::default();
        wlr_roundtrip(&conn, &mut queue, &mut state, deadline)?;
        if state.manager.is_none() {
            return Ok(None);
        }
        for _ in 0..4 {
            wlr_roundtrip(&conn, &mut queue, &mut state, deadline)?;
        }
        let Some(seat) = state.seats.selected() else {
            anyhow::bail!(
                "foreground_unavailable: Wayland compositor exposed \
                 zwlr_foreign_toplevel_manager_v1 but no wl_seat to activate window {window_id} \
                 for pid {pid}; no input was sent"
            );
        };

        let mut ownership = listed_pid_ownership(pid, window_id);
        let mut identity = cached_wlr_identity(window_id);
        let mut atspi_windows: Option<Vec<WindowInfo>> = None;
        if pid != 0
            && crate::proc_fs::process_instance_id(pid).is_some()
            && (ownership == PidOwnership::Unknown || identity.is_none())
        {
            let fetched_atspi = wayland_atspi_windows(None);
            refresh_wlr_registry(&state, window_id, &fetched_atspi);
            ownership = listed_pid_ownership(pid, window_id);
            identity = cached_wlr_identity(window_id);
            atspi_windows = Some(fetched_atspi);
        }
        verify_pid_ownership(pid, window_id, ownership)?;

        if identity.is_none() {
            let fetched = atspi_windows.get_or_insert_with(|| wayland_atspi_windows(None));
            identity = atspi_wlr_identity(pid, window_id, fetched);
        }
        let snapshot = snapshot_toplevels(&state);
        let target_protocol_id = resolve_target(window_id, identity.as_ref(), &snapshot)
            .map_err(|error| anyhow::Error::msg(format_resolve_error(pid, window_id, error)))?;

        Ok(Some(Self {
            conn,
            queue,
            state,
            seat,
            target_protocol_id,
            target_pid: pid,
            target_window_id: window_id,
        }))
    }

    /// Refresh live toplevel state inside the foreground transaction lock and
    /// return whether the target must be activated (and which prior toplevel
    /// to restore afterwards).
    pub(crate) fn save(
        &mut self,
        deadline: std::time::Instant,
    ) -> anyhow::Result<crate::wlr_foreign_toplevel::SavePlan> {
        use crate::wlr_foreign_toplevel::{format_resolve_error, plan_save};
        wlr_roundtrip(&self.conn, &mut self.queue, &mut self.state, deadline)?;
        let snapshot = snapshot_toplevels(&self.state);
        plan_save(self.target_protocol_id, &snapshot).map_err(|error| {
            anyhow::Error::msg(format_resolve_error(
                self.target_pid,
                self.target_window_id,
                error,
            ))
        })
    }

    /// Activate the resolved target toplevel and confirm via read-back that it
    /// became activated before `deadline`.
    pub(crate) fn focus(&mut self, deadline: std::time::Instant) -> anyhow::Result<()> {
        let label = format!(
            "Wayland window {} for pid {}",
            self.target_window_id, self.target_pid
        );
        match self.activate_and_confirm(
            self.target_protocol_id,
            deadline,
            &label,
            "; no input was sent",
        )? {
            ConfirmOutcome::Confirmed => Ok(()),
            ConfirmOutcome::Closed => anyhow::bail!(
                "foreground_unavailable: {label} closed before activation was confirmed; \
                 no input was sent"
            ),
            ConfirmOutcome::TimedOut => {
                let active =
                    crate::wlr_foreign_toplevel::active_summary(&snapshot_toplevels(&self.state));
                anyhow::bail!(
                    "foreground_unavailable: Wayland compositor did not confirm activation of \
                     {label} (active: {active}); no input was sent"
                );
            }
        }
    }

    /// Restore `prior` when it is still open, not already active, and focus
    /// did not move to a third window during the transaction body.
    pub(crate) fn restore(
        &mut self,
        prior: Option<u32>,
        deadline: std::time::Instant,
    ) -> anyhow::Result<()> {
        use crate::wlr_foreign_toplevel::{plan_restore, RestorePlan};
        let Some(prior_id) = prior else {
            return Ok(());
        };
        wlr_roundtrip(&self.conn, &mut self.queue, &mut self.state, deadline)?;
        let snapshot = snapshot_toplevels(&self.state);
        let RestorePlan::Activate(id) =
            plan_restore(self.target_protocol_id, Some(prior_id), &snapshot)
        else {
            return Ok(());
        };
        let label = format!("prior Wayland toplevel {id}");
        match self.activate_and_confirm(id, deadline, &label, "")? {
            ConfirmOutcome::Confirmed | ConfirmOutcome::Closed => Ok(()),
            ConfirmOutcome::TimedOut => {
                let active =
                    crate::wlr_foreign_toplevel::active_summary(&snapshot_toplevels(&self.state));
                anyhow::bail!(
                    "Wayland compositor did not confirm activation of {label} (active: {active})"
                );
            }
        }
    }

    fn activate_and_confirm(
        &mut self,
        protocol_id: u32,
        deadline: std::time::Instant,
        label: &str,
        suffix: &str,
    ) -> anyhow::Result<ConfirmOutcome> {
        use crate::wlr_foreign_toplevel::{check_activation, ActivationState};
        let Some(handle) = self.state.handles.get(&protocol_id).cloned() else {
            return Ok(ConfirmOutcome::Closed);
        };
        if std::time::Instant::now() >= deadline {
            anyhow::bail!(
                "foreground_unavailable: action deadline expired before activating {label}{suffix}"
            );
        }
        handle.activate(&self.seat);
        let mut closed = false;
        let confirmed = crate::interaction::confirm(deadline, |limit| -> anyhow::Result<bool> {
            wlr_roundtrip(&self.conn, &mut self.queue, &mut self.state, limit)?;
            let snapshot = snapshot_toplevels(&self.state);
            match check_activation(protocol_id, &snapshot) {
                ActivationState::Confirmed => Ok(true),
                ActivationState::Pending => Ok(false),
                ActivationState::Closed => {
                    closed = true;
                    Ok(true)
                }
            }
        })?;
        if closed {
            Ok(ConfirmOutcome::Closed)
        } else if confirmed {
            Ok(ConfirmOutcome::Confirmed)
        } else {
            Ok(ConfirmOutcome::TimedOut)
        }
    }
}

/// Query one `wl_output`'s pixel dimensions via a short Wayland roundtrip,
/// independent of the virtual-pointer protocol. Only used by the libei click to
/// resolve its `(0, 0)` centre default; it is not the desktop layout, so it
/// must not bound coordinates. Falls back to `(1, 1)` when no output reports a mode.
#[cfg(feature = "portal-input")]
fn output_dimensions() -> anyhow::Result<(u32, u32)> {
    let conn = Connection::connect_to_env()?;
    let mut queue = conn.new_event_queue::<State>();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());
    let mut state = State::default();
    queue.roundtrip(&mut state)?;
    for _ in 0..4 {
        queue.roundtrip(&mut state)?;
    }
    Ok((state.output_w.max(1), state.output_h.max(1)))
}

/// Linux evdev codes used by the virtual pointer, nested compositor and EIS.
#[derive(Debug, Clone, Copy)]
#[repr(u32)]
pub enum PointerButton {
    Left = BTN_LEFT,
    Right = 0x111,
    Middle = 0x112,
}

impl From<u8> for PointerButton {
    fn from(button: u8) -> Self {
        match button {
            2 => Self::Middle,
            3 => Self::Right,
            _ => Self::Left,
        }
    }
}

pub fn evdev_pointer_button(button: u8) -> u32 {
    PointerButton::from(button) as u32
}

fn monotonic_us() -> u64 {
    let mut value = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut value) } != 0 {
        return 0;
    }
    (value.tv_sec as u64)
        .saturating_mul(1_000_000)
        .saturating_add(value.tv_nsec as u64 / 1000)
}

/// Wayland uses a wrapping 32-bit millisecond clock.
fn event_time_ms() -> u32 {
    ((monotonic_us() / 1000) as u32).max(1)
}

/// Click through a foreground target already guarded by
/// [`crate::interaction::with_target_foreground`]. wlroots keeps its native
/// virtual-pointer path.
/// If that path is unavailable and libei needs a potentially blocking portal
/// readiness wait, re-enter the exact foreground guard *after* readiness so
/// KWin/GNOME/Sway ownership and focus are freshly verified immediately before
/// the actual libei dispatch.
#[cfg(feature = "portal-input")]
pub fn click_focused(
    req: Request<'_>,
    at: AimedPoint,
    count: u32,
    button: u8,
) -> anyhow::Result<()> {
    let (x, y) = at.point;
    with_libei_fallback(
        || click_vptr(req, None, at, count, button, None),
        || {
            libei::wait_pointer_ready()?;
            if let Some(target) = req.target {
                return crate::interaction::with_target_foreground(
                    req,
                    target.pid,
                    target.id,
                    crate::interaction::RestoreMode::RestorePrevious,
                    |req| libei_click(req, x, y, count, button),
                );
            }
            libei_click(req, x, y, count, button)
        },
    )
}

#[cfg(not(feature = "portal-input"))]
pub fn click_focused(
    req: Request<'_>,
    at: AimedPoint,
    count: u32,
    button: u8,
) -> anyhow::Result<()> {
    click_vptr(req, None, at, count, button, None)
}

/// Refuse when the compositor's pointer space no longer matches the extent
/// the session scales `motion_absolute` by: every motion would land elsewhere.
fn pointer_space_holds(
    session: (i32, i32, u32, u32),
    current: (i32, i32, u32, u32),
) -> anyhow::Result<()> {
    let current = select_virtual_pointer_space((1, 1), Some(current));
    anyhow::ensure!(
        session == current,
        "foreground_unavailable: the niri pointer space changed from {session:?} to {current:?}; take a new screenshot"
    );
    Ok(())
}

/// Deliver the `count` events of one gesture, the presses of a click train
/// or the ticks of a scroll, rechecking right before each one. `between`
/// separates two events (a pause, and any motion that re-aims the pointer)
/// and runs before the recheck, so nothing waits between the check and the
/// event. A first press can close its target or open another window over
/// the point, so the next press would reach whatever is there now: it stops
/// instead. A refusal after an event landed says how many did, without the
/// `foreground_unavailable` prefix that would report no effect.
fn gated_events<S>(
    sess: &mut S,
    count: u32,
    (gesture, events): (&str, &str),
    mut between: impl FnMut(&mut S) -> anyhow::Result<()>,
    mut recheck: impl FnMut(&S) -> anyhow::Result<()>,
    mut deliver: impl FnMut(&mut S, u32) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let count = count.max(1);
    for i in 0..count {
        if i > 0 {
            between(sess)?;
        }
        if let Err(refusal) = recheck(sess) {
            if i == 0 {
                return Err(refusal);
            }
            anyhow::bail!("{gesture} stopped after {i} of {count} {events}: {refusal}");
        }
        deliver(sess, i)?;
    }
    Ok(())
}

/// Move a pressed button through `path`, rechecking right before each motion.
/// The layout or the pointer space can change while the button is held (an
/// output rescaled by the press), and the rest of the path would then land
/// elsewhere: a refusal releases the button where the pointer is and says how
/// far the drag got. The press went out, so it never reads as no effect.
fn held_motions<S>(
    sess: &mut S,
    path: impl ExactSizeIterator<Item = (u32, u32)>,
    mut recheck: impl FnMut(&S) -> anyhow::Result<()>,
    mut motion: impl FnMut(&mut S, (u32, u32)) -> anyhow::Result<()>,
    release: impl FnOnce(&mut S) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let total = path.len();
    for (i, point) in path.enumerate() {
        if let Err(refusal) = recheck(sess) {
            match release(sess) {
                Ok(()) => anyhow::bail!(
                    "drag stopped after {i} of {total} motions, and the button was released: {refusal}"
                ),
                Err(error) => anyhow::bail!(
                    "drag stopped after {i} of {total} motions, and releasing the button failed ({error:#}): {refusal}"
                ),
            }
        }
        motion(sess, point)?;
    }
    Ok(())
}

/// The legacy wlroots route sends a click at `(0, 0)` to the output centre.
/// On Hyprland and niri callers address the global layout, where `(0, 0)` is
/// a real point (a window or bar at the top-left corner).
fn centres_origin_click(x: i32, y: i32, layout_addressed: bool) -> bool {
    x == 0 && y == 0 && !layout_addressed
}

/// On niri, admit the action's pointer input through [`niri::prepare_target`]:
/// input addressed to a window, by id or by an outer foreground target,
/// proves each layout point lands on that window and then activates it.
/// Desktop-scope input names no window: its points are pixels of the single
/// output. Recheck the gate with [`niri_gate_holds`] before each event.
fn niri_pointer_gate(
    req: Request<'_>,
    window_id: Option<u64>,
    desktop: Option<&DesktopInputSpace>,
    sess: &VptrSession,
    points: &[AimedPoint],
) -> anyhow::Result<Option<niri::PointerGate>> {
    if !niri::is_session() {
        return Ok(None);
    }
    let window_id = window_id.or_else(|| {
        req.target
            .filter(|_| desktop.is_none())
            .map(|window| window.id)
    });
    let target = match (window_id, desktop) {
        (Some(id), _) => niri::Target::Window(id),
        (None, Some(_)) => niri::Target::Desktop,
        (None, None) => niri::Target::Unaddressed,
    };
    let space = (sess.origin_x, sess.origin_y, sess.output_w, sess.output_h);
    niri::prepare_target(req, target, space, points)
}

fn niri_gate_holds(gate: &mut Option<niri::PointerGate>) -> anyhow::Result<()> {
    gate.as_mut().map_or(Ok(()), niri::PointerGate::holds)
}

/// wlroots virtual-pointer implementation of [`click`]. Falls back to libei via
/// [`with_libei_fallback`] when the compositor exposes no virtual-pointer.
fn click_vptr(
    req: Request<'_>,
    window_id: Option<u64>,
    at: AimedPoint,
    count: u32,
    button: u8,
    desktop: Option<&DesktopInputSpace>,
) -> anyhow::Result<()> {
    let mut sess = open_vptr_session_in(req, window_id, desktop.and_then(|d| d.snapshot.as_ref()))?;
    req.pause(std::time::Duration::from_millis(40));
    let (w, h) = (sess.output_w, sess.output_h);
    let (x, y) = at.point;
    let centre = centres_origin_click(
        x,
        y,
        hyprland::is_session() || niri::is_session() || umbriel_ipc::is_session(),
    );
    let (px, py) = if centre {
        (w / 2, h / 2)
    } else {
        sess.abs(x, y)
    };
    let aimed = if centre {
        (sess.origin_x + px as i32, sess.origin_y + py as i32).into()
    } else {
        at
    };
    let mut gate = niri_pointer_gate(req, window_id, desktop, &sess, &[aimed])?;
    let btn = evdev_pointer_button(button);
    sess.point_at(req, px, py)?;
    req.pause(std::time::Duration::from_millis(15));
    gated_events(
        &mut sess,
        count,
        ("click", "presses"),
        |sess| {
            req.pause(std::time::Duration::from_millis(80));
            sess.motion(req, px, py)?;
            req.pause(std::time::Duration::from_millis(15));
            Ok(())
        },
        |_| niri_gate_holds(&mut gate),
        |sess, _| {
            sess.press(req, btn)?;
            req.pause(std::time::Duration::from_millis(20));
            sess.release(btn)
        },
    )?;
    // Keep the synthetic-cursor registry in sync with the warp we just
    // performed so a subsequent pointer metadata read reflects reality.
    record_synth_cursor(sess.origin_x + px as i32, sess.origin_y + py as i32);
    sess.finish()
}

/// Synthesize a vertical or horizontal scroll on the activated toplevel. Each
/// tick emits an `axis_source(wheel)` + `axis_discrete(1)` pair through the
/// virtual-pointer protocol, mirroring how a real wheel notch decomposes. The
/// magnitude follows wl_pointer convention: ±10 (in wl_fixed = ×256) per tick.
pub fn scroll(
    req: Request<'_>,
    window_id: u64,
    direction: &str,
    amount: u32,
) -> anyhow::Result<()> {
    scroll_at(req, window_id, None, direction, amount)
}

/// Translate window-local screenshot coordinates into compositor output
/// coordinates when the active compositor exposes the target geometry.
/// On niri a window without a reported place (a tiled one) refuses: passing
/// `(x, y)` through would aim window-local coordinates at the layout origin.
/// On niri the point carries the rectangle used, so the pointer gate refuses
/// if the window moved before the input is sent.
pub fn window_local_to_output(window_id: u64, x: i32, y: i32) -> anyhow::Result<AimedPoint> {
    if niri::is_session() {
        return niri::aim(window_id, x, y);
    }
    Ok(window_geometry(window_id)
        .map(|(window_x, window_y, _, _)| (window_x.saturating_add(x), window_y.saturating_add(y)))
        .unwrap_or((x, y))
        .into())
}

/// Resolve geometry through stable title/app identity when a foreign-toplevel
/// object ID came from an earlier Wayland connection. Protocol object IDs are
/// connection-local, so direct equality is only a fast path.
pub fn window_geometry(window_id: u64) -> Option<(i32, i32, u32, u32)> {
    if is_wayland() && hyprland::is_session() {
        // Do not fall back to title, app-id, X11, or another compositor when
        // an explicit native Hyprland address is missing.
        return hyprland::window_for_address(window_id).map(|w| (w.x, w.y, w.width, w.height));
    }
    if niri::is_session() {
        // Only a placed floating niri window has geometry. A tiled one has
        // none, and no title or app-id match may supply it.
        let placed = niri::window_for_id(window_id).ok()?.placement.ok()?;
        return Some((
            placed.rect.x,
            placed.rect.y,
            placed.rect.width,
            placed.rect.height,
        ));
    }
    if let Some(window) = window_tree::by_id(window_id) {
        return Some((window.x, window.y, window.width, window.height));
    }

    let identity = identity_for(window_id);
    if let Some(identity) = identity.as_ref() {
        if let Some(windows) = sway_ipc::list_windows() {
            let title_matches = windows
                .iter()
                .filter(|window| !identity.title.is_empty() && window.title == identity.title)
                .collect::<Vec<_>>();
            if title_matches.len() == 1 {
                let window = title_matches[0];
                return Some((window.x, window.y, window.width, window.height));
            }
            let app_matches = windows
                .iter()
                .filter(|window| !identity.app_id.is_empty() && window.app_id == identity.app_id)
                .collect::<Vec<_>>();
            if app_matches.len() == 1 {
                let window = app_matches[0];
                return Some((window.x, window.y, window.width, window.height));
            }
        }
    }

    let windows = list_windows_dispatch(None);
    if let Some(window) = windows
        .iter()
        .find(|window| window.xid == window_id && window.width > 0 && window.height > 0)
    {
        return Some((window.x, window.y, window.width, window.height));
    }
    let identity = identity?;
    let title_matches = windows
        .iter()
        .filter(|window| {
            window.width > 0
                && window.height > 0
                && !identity.title.is_empty()
                && undecorated_native_title(window) == identity.title
        })
        .collect::<Vec<_>>();
    if title_matches.len() == 1 {
        let window = title_matches[0];
        return Some((window.x, window.y, window.width, window.height));
    }
    let app_matches = windows
        .iter()
        .filter(|window| {
            window.width > 0
                && window.height > 0
                && !identity.app_id.is_empty()
                && window.app_name == identity.app_id
        })
        .collect::<Vec<_>>();
    (app_matches.len() == 1).then(|| {
        let window = app_matches[0];
        (window.x, window.y, window.width, window.height)
    })
}

/// Scroll after positioning the synthetic pointer over an output-relative
/// target. Wayland routes wheel events to the surface beneath the pointer, so
/// pixel-addressed scrolls must not inherit an unrelated cursor position.
pub fn scroll_at(
    req: Request<'_>,
    window_id: u64,
    point: Option<AimedPoint>,
    direction: &str,
    amount: u32,
) -> anyhow::Result<()> {
    let direction = direction.to_string();
    kwin_bound(req, Some(window_id), |req| {
        with_libei_fallback(
            || scroll_vptr(req, Some(window_id), point, &direction, amount, None),
            #[cfg(feature = "portal-input")]
            || {
                libei::wait_scroll_ready()?;
                activate_window_for_input(req, window_id)?;
                if let Some(AimedPoint { point: (x, y), .. }) = point {
                    libei_move_absolute(req, x, y)?;
                }
                libei_scroll(req, &direction, amount)
            },
        )
    })
}

/// wlroots virtual-pointer implementation of [`scroll`].
fn scroll_vptr(
    req: Request<'_>,
    window_id: Option<u64>,
    point: Option<AimedPoint>,
    direction: &str,
    amount: u32,
    desktop: Option<&DesktopInputSpace>,
) -> anyhow::Result<()> {
    // A niri window scroll without a point aims at the window's centre, so
    // the wheel provably reaches the window rather than whatever is under the
    // pointer.
    let point = match (point, window_id) {
        (None, Some(id)) if niri::is_session() => {
            let (_, _, width, height) = window_geometry(id).ok_or_else(|| {
                anyhow::anyhow!(
                    "foreground_unavailable: niri reports no on-screen place for window {id}; pass a point inside a floating window"
                )
            })?;
            Some(niri::aim(id, (width / 2) as i32, (height / 2) as i32)?)
        }
        (point, _) => point,
    };
    let mut sess = open_vptr_session_in(req, window_id, desktop.and_then(|d| d.snapshot.as_ref()))?;
    let mut gate = None;
    if let Some(aimed) = point {
        let (px, py) = sess.abs(aimed.point.0, aimed.point.1);
        gate = niri_pointer_gate(req, window_id, desktop, &sess, &[aimed])?;
        sess.point_at(req, px, py)?;
        record_synth_cursor(sess.origin_x + px as i32, sess.origin_y + py as i32);
        req.pause(std::time::Duration::from_millis(15));
    }
    let (axis, sign): (Axis, i32) = match direction.to_ascii_lowercase().as_str() {
        "up" => (Axis::VerticalScroll, -1),
        "down" => (Axis::VerticalScroll, 1),
        "left" => (Axis::HorizontalScroll, -1),
        "right" => (Axis::HorizontalScroll, 1),
        other => anyhow::bail!("unknown scroll direction: {other}"),
    };
    // axis_discrete: `value` is logical units (the wayland-rs wrapper
    // converts to wl_fixed internally); `discrete` is the tick count.
    let value: f64 = (sign as f64) * 10.0;
    gated_events(
        &mut sess,
        amount,
        ("scroll", "ticks"),
        |_| {
            req.pause(std::time::Duration::from_millis(25));
            Ok(())
        },
        |_| niri_gate_holds(&mut gate),
        |sess, _| {
            sess.send(req, |vptr| {
                vptr.axis_source(AxisSource::Wheel);
                vptr.axis_discrete(event_time_ms(), axis, value, sign);
            })
        },
    )?;
    sess.finish()
}

fn record_synth_cursor(x: i32, y: i32) {
    session().last_motion = Some((x, y));
}

/// The last position sent by this process, independent of physical motion.
pub fn last_synth_cursor_pos() -> Option<(i32, i32)> {
    session().last_motion
}

impl CursorReadoutRoute {
    /// Read the pointer on this route. An error carries the whole message.
    pub(crate) fn read(self) -> anyhow::Result<CursorReadout> {
        match self {
            // Hyprland reports the real pointer over IPC; return it in the
            // desktop-frame coordinates that get_desktop_state and desktop
            // actions use. The synthetic registry holds layout coordinates,
            // not the desktop frame, so a failed compositor query is an error.
            CursorReadoutRoute::Hyprland => hyprland::cursor_position()
                .and_then(|pos| {
                    let (x, y) = hyprland::cursor_in_frame(&hyprland::desktop_frame()?, pos);
                    Ok(CursorReadout::Compositor(x, y))
                })
                .map_err(|e| {
                    anyhow::anyhow!("Could not read the Hyprland pointer position: {e:#}")
                }),
            // Native Wayland has no protocol for clients to query the real
            // global cursor position, so report the synthetic registry that
            // records every `motion_absolute` this process emits.
            CursorReadoutRoute::LastSynthetic => {
                // The registry holds layout coordinates; a KWin or Mutter
                // desktop frame can start elsewhere, and agents read this in
                // that frame.
                let frame = logical_desktop_layout()
                    .map_err(|e| anyhow::anyhow!("Could not read the desktop layout: {e:#}"))?
                    .map(|l| l.frame);
                let in_frame =
                    |(x, y): (i32, i32)| frame.as_ref().map_or((x, y), |f| f.from_layout(x, y));
                Ok(CursorReadout::Unsupported {
                    last_synthetic: last_synth_cursor_pos().map(in_frame),
                })
            }
            CursorReadoutRoute::X11 => {
                x11_pointer_position().map(|(x, y)| CursorReadout::X11(x, y))
            }
        }
    }
}

/// The real pointer position on the X11 root window.
fn x11_pointer_position() -> anyhow::Result<(i32, i32)> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::ConnectionExt as _;
    use x11rb::rust_connection::RustConnection;
    let (conn, screen_num) = RustConnection::connect(None)?;
    let root = conn.setup().roots[screen_num].root;
    let reply = conn.query_pointer(root)?.reply()?;
    Ok((reply.root_x as i32, reply.root_y as i32))
}

fn move_cursor_absolute_vptr(
    req: Request<'_>,
    window_id: Option<u64>,
    x: i32,
    y: i32,
    desktop: Option<&DesktopInputSpace>,
) -> anyhow::Result<()> {
    let mut sess = open_vptr_session_in(req, window_id, desktop.and_then(|d| d.snapshot.as_ref()))?;
    let (px, py) = sess.abs(x, y);
    niri_pointer_gate(req, window_id, desktop, &sess, &[(x, y).into()])?;
    sess.motion(req, px, py)?;
    record_synth_cursor(sess.origin_x + px as i32, sess.origin_y + py as i32);
    sess.finish()
}

/// Press-drag-release on a native Wayland toplevel. Emits one button press at
/// `(from_x, from_y)`, then `steps` interpolated motion events along the
/// straight segment to `(to_x, to_y)`, then a release. Coordinates are
/// output-relative; window-local coords need the nested cua-compositor
/// injection socket (`CUA_INJECT_SOCKET`).
pub fn drag(
    req: Request<'_>,
    window_id: u64,
    from: AimedPoint,
    to: AimedPoint,
    steps: u32,
    duration_ms: u64,
    button: u8,
) -> anyhow::Result<()> {
    #[cfg(not(feature = "portal-input"))]
    let _ = duration_ms;
    kwin_bound(req, Some(window_id), |req| {
        with_libei_fallback(
            || drag_vptr(req, Some(window_id), from, to, steps, button, None),
            #[cfg(feature = "portal-input")]
            || {
                libei::wait_pointer_ready()?;
                activate_window_for_input(req, window_id)?;
                libei_drag(req, from.point, to.point, steps, duration_ms, button)
            },
        )
    })
}

/// The most intermediate motions a drag sends: the `steps` maximum the drag
/// tools advertise.
const MAX_DRAG_STEPS: u32 = 200;

/// A drag's motions after its press: `steps` points from `from` toward `to`,
/// each aimed through `aim`, then `end`. `steps` is clamped to
/// `1..=MAX_DRAG_STEPS`, and each point is computed only when it is sent.
fn drag_path(
    from: (i32, i32),
    to: (i32, i32),
    steps: u32,
    end: (u32, u32),
    mut aim: impl FnMut(i32, i32) -> (u32, u32),
) -> impl ExactSizeIterator<Item = (u32, u32)> {
    let n = steps.clamp(1, MAX_DRAG_STEPS) as usize;
    (1..n + 2).map(move |s| {
        if s > n {
            return end;
        }
        let t = s as f64 / n as f64;
        // In i64, the distance between any two i32 points cannot overflow.
        let x = (f64::from(from.0) + (i64::from(to.0) - i64::from(from.0)) as f64 * t).round();
        let y = (f64::from(from.1) + (i64::from(to.1) - i64::from(from.1)) as f64 * t).round();
        aim(x as i32, y as i32)
    })
}

/// wlroots virtual-pointer implementation of [`drag`].
fn drag_vptr(
    req: Request<'_>,
    window_id: Option<u64>,
    from: AimedPoint,
    to: AimedPoint,
    steps: u32,
    button: u8,
    desktop: Option<&DesktopInputSpace>,
) -> anyhow::Result<()> {
    let mut sess = open_vptr_session_in(req, window_id, desktop.and_then(|d| d.snapshot.as_ref()))?;
    req.pause(std::time::Duration::from_millis(40));
    let (w, h) = (sess.output_w, sess.output_h);
    let btn = evdev_pointer_button(button);
    let (origin_x, origin_y) = (sess.origin_x, sess.origin_y);
    let clamp_xy = |x: i32, y: i32| pointer_abs(origin_x, origin_y, w, h, x, y);
    let ((from_x, from_y), (to_x, to_y)) = (from.point, to.point);
    let (fx, fy) = clamp_xy(from_x, from_y);
    let (tx, ty) = clamp_xy(to_x, to_y);
    let mut gate = niri_pointer_gate(req, window_id, desktop, &sess, &[from, to])?;
    sess.motion(req, fx, fy)?;
    req.pause(std::time::Duration::from_millis(15));
    niri_gate_holds(&mut gate)?;
    sess.press(req, btn)?;
    let path = drag_path((from_x, from_y), (to_x, to_y), steps, (tx, ty), clamp_xy);
    held_motions(
        &mut sess,
        path,
        |_| niri_gate_holds(&mut gate),
        |sess, (x, y)| {
            sess.motion(req, x, y)?;
            req.pause(std::time::Duration::from_millis(8));
            Ok(())
        },
        |sess| sess.release(btn),
    )?;
    // Sync the synthetic-cursor registry with the drag endpoint so a
    // subsequent pointer metadata read reports where we left the pointer.
    record_synth_cursor(origin_x + tx as i32, origin_y + ty as i32);
    sess.release(btn)?;
    sess.finish()
}

impl DesktopPointerRoute {
    /// Click a desktop-frame point without selecting or activating a
    /// toplevel: the Wayland peer of an XTest root-window click.
    pub(crate) fn click(
        self,
        req: Request<'_>,
        space: &DesktopInputSpace,
        (x, y): (i32, i32),
        count: usize,
        button: u8,
        modifiers: &[&str],
    ) -> Outcome<()> {
        match self {
            DesktopPointerRoute::Injected => {
                if !is_inject_mode() {
                    return Outcome::NotApplicable;
                }
                let btn = evdev_pointer_button(button);
                inject_send(req, &[format!("d {x} {y} {} {btn}", (count as u32).max(1))]).into()
            }
            DesktopPointerRoute::VirtualPointer => {
                let (x, y) = match space.input_layout(x, y) {
                    Ok(point) => point,
                    Err(error) => return Outcome::Refused(error),
                };
                let on_niri = niri::is_session();
                virtual_pointer_outcome(
                    on_niri,
                    click_vptr(req, None, (x, y).into(), count as u32, button, Some(space)),
                )
            }
            #[cfg(feature = "portal-input")]
            DesktopPointerRoute::Libei => space
                .input_layout(x, y)
                .and_then(|(x, y)| libei_click_point(req, x, y, count as u32, button))
                .into(),
            DesktopPointerRoute::X11 => crate::input::send_click_xtest_desktop_with_modifiers(
                req, x, y, button, count, modifiers,
            )
            .into(),
        }
    }

    /// Scroll at a desktop-frame point without activating a named toplevel.
    pub(crate) fn scroll(
        self,
        req: Request<'_>,
        space: &DesktopInputSpace,
        (x, y): (i32, i32),
        direction: &str,
        ticks: u32,
        amount: usize,
    ) -> Outcome<()> {
        match self {
            DesktopPointerRoute::Injected => {
                if !is_inject_mode() {
                    return Outcome::NotApplicable;
                }
                inject_scroll_desktop(req, x, y, direction, ticks).into()
            }
            DesktopPointerRoute::VirtualPointer => {
                let (x, y) = match space.input_layout(x, y) {
                    Ok(point) => point,
                    Err(error) => return Outcome::Refused(error),
                };
                let on_niri = niri::is_session();
                virtual_pointer_outcome(
                    on_niri,
                    scroll_vptr(
                        req,
                        None,
                        Some((x, y).into()),
                        direction,
                        ticks,
                        Some(space),
                    ),
                )
            }
            #[cfg(feature = "portal-input")]
            DesktopPointerRoute::Libei => space
                .input_layout(x, y)
                .and_then(|(x, y)| {
                    libei::wait_scroll_ready()?;
                    libei_move_absolute(req, x, y)?;
                    libei_scroll(req, direction, ticks)
                })
                .into(),
            DesktopPointerRoute::X11 => {
                crate::input::send_scroll_xtest_desktop(req, x, y, direction, amount).into()
            }
        }
    }

    /// Drag through desktop-frame points without activating a named toplevel.
    pub(crate) fn drag(
        self,
        req: Request<'_>,
        space: &DesktopInputSpace,
        drag: DesktopDrag<'_>,
    ) -> Outcome<()> {
        let DesktopDrag {
            from,
            to,
            steps,
            duration_ms,
            button,
            modifiers,
        } = drag;
        let layout = || -> anyhow::Result<_> {
            Ok((
                space.input_layout(from.0, from.1)?,
                space.input_layout(to.0, to.1)?,
            ))
        };
        match self {
            DesktopPointerRoute::Injected => {
                if !is_inject_mode() {
                    return Outcome::NotApplicable;
                }
                inject_drag_desktop(
                    req,
                    from,
                    to,
                    steps as u32,
                    duration_ms,
                    evdev_pointer_button(button),
                )
                .into()
            }
            DesktopPointerRoute::VirtualPointer => {
                let (from, to) = match layout() {
                    Ok(points) => points,
                    Err(error) => return Outcome::Refused(error),
                };
                let on_niri = niri::is_session();
                virtual_pointer_outcome(
                    on_niri,
                    drag_vptr(
                        req,
                        None,
                        from.into(),
                        to.into(),
                        steps as u32,
                        button,
                        Some(space),
                    ),
                )
            }
            #[cfg(feature = "portal-input")]
            DesktopPointerRoute::Libei => layout()
                .and_then(|(from, to)| {
                    libei::wait_pointer_ready()?;
                    libei_drag(req, from, to, steps as u32, duration_ms, button)
                })
                .into(),
            DesktopPointerRoute::X11 => crate::input::send_drag_xtest_desktop_with_modifiers(
                req,
                from.0,
                from.1,
                to.0,
                to.1,
                button,
                duration_ms,
                steps,
                modifiers,
            )
            .into(),
        }
    }

    /// Warp the cursor to a desktop-frame point (the `get_desktop_state`
    /// frame), returning the transport that moved it.
    pub(crate) fn move_cursor(
        self,
        req: Request<'_>,
        space: &DesktopInputSpace,
        (x, y): (i32, i32),
    ) -> Outcome<ActionTransport> {
        match self {
            DesktopPointerRoute::Injected => Outcome::NotApplicable,
            DesktopPointerRoute::VirtualPointer => {
                let (x, y) = match space.input_layout(x, y) {
                    Ok(point) => point,
                    Err(error) => return Outcome::Refused(error),
                };
                let on_niri = niri::is_session();
                virtual_pointer_outcome(
                    on_niri,
                    move_cursor_absolute_vptr(req, None, x, y, Some(space))
                        .map(|()| ActionTransport::LinuxWaylandVirtualPointer),
                )
            }
            #[cfg(feature = "portal-input")]
            DesktopPointerRoute::Libei => space
                .input_layout(x, y)
                .and_then(|(x, y)| libei_move_absolute(req, x, y))
                .map(|()| ActionTransport::LinuxLibei)
                .into(),
            DesktopPointerRoute::X11 => crate::input::send_move_xtest_desktop(req, x, y)
                .map(|()| ActionTransport::LinuxXTest)
                .into(),
        }
    }
}

/// Type into an already verified surface. Validate and normalize the
/// entire string before emitting anything, even for per-character pacing.
pub fn type_text_focused(req: Request<'_>, text: &str) -> anyhow::Result<Option<KeyboardVia>> {
    type_text_focused_paced(req, text, std::time::Duration::ZERO)
}

pub fn type_text_focused_paced(
    req: Request<'_>,
    text: &str,
    gap: std::time::Duration,
) -> anyhow::Result<Option<KeyboardVia>> {
    let text = text_keys::typable_text(text)?;
    if text.is_empty() {
        return Ok(None);
    }
    if gap.is_zero() {
        return Keyboard::Text(&text).send(req, None).map(Some);
    }
    let total = text.chars().count();
    let mut route = None;
    let mut buf = [0u8; 4];
    for (done, ch) in text.chars().enumerate() {
        route = Some(
            match Keyboard::Text(ch.encode_utf8(&mut buf)).send(req, None) {
                Err(error) if done > 0 => return Err(stopped_after(done, total, &error)),
                result => result?,
            },
        );
        req.pause(gap);
    }
    Ok(route)
}

fn stopped_after(done: usize, total: usize, error: &anyhow::Error) -> anyhow::Error {
    let detail = format!("{error:#}");
    let detail = detail
        .strip_suffix(text_keys::NOTHING_TYPED)
        .map_or(detail.as_str(), |rest| rest.trim_end_matches("; "));
    anyhow::anyhow!("type_text stopped after {done} of {total} characters: {detail}")
}

pub fn press_key_focused(req: Request<'_>, key: &str) -> anyhow::Result<KeyboardVia> {
    Keyboard::Key(key).send(req, None)
}

pub fn hotkey(req: Request<'_>, window_id: u64, keys: &[String]) -> anyhow::Result<()> {
    Keyboard::Chord(keys).send(req, Some(window_id)).map(drop)
}

pub fn hotkey_focused(req: Request<'_>, keys: &[String]) -> anyhow::Result<KeyboardVia> {
    Keyboard::Chord(keys).send(req, None)
}

fn wtype_hotkey_args(mods: &[String], keysym: &str) -> Vec<String> {
    // Keep the same harmless first-event primer used by `press_key`. A fresh
    // virtual-keyboard object on headless seats can drop its first event. Give
    // wlroots one event cycle after the primer and modifier transitions;
    // otherwise Chromium can miss a coalesced shortcut even though wtype exits
    // successfully.
    let mut args: Vec<String> = vec!["-k".into(), "Shift_L".into(), "-s".into(), "30".into()];
    for m in mods {
        args.push("-M".into());
        args.push(m.clone());
    }
    args.push("-s".into());
    args.push("20".into());
    args.push("-k".into());
    args.push(keysym.to_owned());
    args.push("-s".into());
    args.push("20".into());
    // Release modifiers in reverse press order.
    for m in mods.iter().rev() {
        args.push("-m".into());
        args.push(m.clone());
    }
    args
}

/// Split a `keys` array into wtype-compatible modifier names and a single
/// final key. Recognised modifier inputs: ctrl/control, alt, shift,
/// super/meta/cmd/command/win/windows. The final key must be the one
/// non-modifier in the list.
fn partition_modifiers(keys: &[String]) -> anyhow::Result<(Vec<String>, String)> {
    let mut mods: Vec<String> = Vec::new();
    let mut non_mods: Vec<String> = Vec::new();
    for k in keys {
        match k.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => mods.push("ctrl".into()),
            "alt" => mods.push("alt".into()),
            "shift" => mods.push("shift".into()),
            "super" | "meta" | "cmd" | "command" | "win" | "windows" => mods.push("logo".into()),
            _ => non_mods.push(k.clone()),
        }
    }
    let final_key = non_mods
        .last()
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("hotkey requires at least one non-modifier key"))?;
    Ok((mods, final_key))
}

/// The keysym of a chord's final key. A letter names its key whatever its
/// case, as the virtual-keyboard chord route reads it: `ctrl+A` is `ctrl+a`,
/// and Shift is held only when asked for.
fn chord_keysym(key: &str) -> String {
    match key.as_bytes() {
        [letter] if letter.is_ascii_alphabetic() => key.to_ascii_lowercase(),
        _ => key_to_keysym(key),
    }
}

/// Map cua key names to X keysym names that `wtype -k` understands. Unknown
/// values pass through (single characters and valid keysym names work as-is).
fn key_to_keysym(key: &str) -> String {
    match key.to_lowercase().as_str() {
        "ctrl" | "control" => "Control_L",
        "alt" => "Alt_L",
        "shift" => "Shift_L",
        "super" | "meta" | "cmd" | "command" | "win" | "windows" => "Super_L",
        "enter" | "return" => "Return",
        "tab" => "Tab",
        "esc" | "escape" => "Escape",
        "space" => "space",
        "backspace" => "BackSpace",
        "delete" | "del" => "Delete",
        "up" => "Up",
        "down" => "Down",
        "left" => "Left",
        "right" => "Right",
        "home" => "Home",
        "end" => "End",
        "pageup" | "page_up" => "Prior",
        "pagedown" | "page_down" => "Next",
        _ => return key.to_string(),
    }
    .to_string()
}

/// Under niri, input goes only to the attested compositor: a failed
/// attested route is refused, keeping its detail, rather than recovered.
fn niri_refuses_libei(detail: String) -> anyhow::Error {
    anyhow::anyhow!(
        "foreground_unavailable: {}; under niri the libei/portal fallback is refused because it is not attested",
        detail.trim_end()
    )
}

#[cfg(feature = "portal-input")]
fn libei_click(req: Request<'_>, x: i32, y: i32, count: u32, button: u8) -> anyhow::Result<()> {
    libei_click_with(req, x, y, count, button, output_dimensions)
}

#[cfg(feature = "portal-input")]
fn libei_click_with(
    req: Request<'_>,
    x: i32,
    y: i32,
    count: u32,
    button: u8,
    dimensions: impl FnOnce() -> anyhow::Result<(u32, u32)>,
) -> anyhow::Result<()> {
    let (px, py) = if (x, y) == (0, 0) {
        let (w, h) = dimensions()?;
        ((w / 2) as i32, (h / 2) as i32)
    } else {
        (x, y)
    };
    libei_click_point(req, px, py, count, button)
}

/// Click exactly at layout point `(x, y)`. Desktop-scope clicks use this: there
/// `(0, 0)` is a real pixel of the screenshot, not "the output centre".
#[cfg(feature = "portal-input")]
fn libei_click_point(
    req: Request<'_>,
    x: i32,
    y: i32,
    count: u32,
    button: u8,
) -> anyhow::Result<()> {
    let btn = PointerButton::from(button);
    libei::Input::MoveAbsolute {
        x: x as f64,
        y: y as f64,
    }
    .send(req)?;
    for i in 0..count.max(1) {
        if i > 0 {
            req.pause(std::time::Duration::from_millis(80));
        }
        libei::Input::Click {
            x: x as f64,
            y: y as f64,
            button: btn,
        }
        .send(req)?;
    }
    record_synth_cursor(x, y);
    Ok(())
}

#[cfg(feature = "portal-input")]
fn libei_scroll(req: Request<'_>, direction: &str, amount: u32) -> anyhow::Result<()> {
    // libei scroll is logical-unit deltas; mirror the wlroots ±10/tick step.
    let (dx, dy): (f64, f64) = match direction.to_ascii_lowercase().as_str() {
        "up" => (0.0, -10.0),
        "down" => (0.0, 10.0),
        "left" => (-10.0, 0.0),
        "right" => (10.0, 0.0),
        other => anyhow::bail!("unknown scroll direction: {other}"),
    };
    for i in 0..amount.max(1) {
        if i > 0 {
            req.pause(std::time::Duration::from_millis(25));
        }
        libei::Input::Scroll { dx, dy }.send(req)?;
    }
    Ok(())
}

#[cfg(feature = "portal-input")]
fn libei_move_absolute(req: Request<'_>, x: i32, y: i32) -> anyhow::Result<()> {
    libei::Input::MoveAbsolute {
        x: x as f64,
        y: y as f64,
    }
    .send(req)?;
    record_synth_cursor(x, y);
    Ok(())
}

#[cfg(feature = "portal-input")]
fn libei_drag(
    req: Request<'_>,
    (from_x, from_y): (i32, i32),
    (to_x, to_y): (i32, i32),
    steps: u32,
    duration_ms: u64,
    button: u8,
) -> anyhow::Result<()> {
    // ei_button exposes separate Press/Released states, so the libei worker can
    // hold the button across the interpolated motion — a genuine
    // press→move→release drag.
    let btn = PointerButton::from(button);
    libei::Input::Drag {
        from: (from_x as f64, from_y as f64),
        to: (to_x as f64, to_y as f64),
        steps,
        duration_ms,
        button: btn,
    }
    .send(req)?;
    record_synth_cursor(to_x, to_y);
    Ok(())
}

/// The time the input route may spend between the parts of `text`, at most.
pub(crate) fn text_pacing(text: &str) -> std::time::Duration {
    #[cfg(feature = "portal-input")]
    {
        libei::text_pacing(text)
    }
    #[cfg(not(feature = "portal-input"))]
    {
        let _ = text;
        std::time::Duration::ZERO
    }
}

#[cfg(feature = "portal-input")]
fn libei_type_text(req: Request<'_>, text: &str) -> anyhow::Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    let baseline = kwin_gate::passed_baseline(req);
    libei::type_text_counted(req, text).map(|presses| {
        kwin_gate::note_expected_key_presses(req, baseline, presses);
    })
}

#[cfg(feature = "portal-input")]
fn libei_press_key(req: Request<'_>, key: &str) -> anyhow::Result<()> {
    let keycode = key_to_evdev(key)
        .ok_or_else(|| anyhow::anyhow!("no evdev keycode mapping for key '{key}' (libei path)"))?;
    let baseline = kwin_gate::passed_baseline(req);
    libei::Input::Keys(vec![
        libei::KeyTransition::Press(keycode),
        libei::KeyTransition::Release(keycode),
    ])
    .send(req)
    .inspect(|()| {
        kwin_gate::note_expected_key_presses(req, baseline, 1);
    })
}

#[cfg(feature = "portal-input")]
fn libei_hotkey_transitions(
    mods: &[String],
    key: &str,
) -> anyhow::Result<(Vec<libei::KeyTransition>, u64)> {
    use libei::KeyTransition::{Press, Release};

    let mut modifier_codes = Vec::with_capacity(mods.len());
    for modifier in mods {
        let code = match modifier.as_str() {
            "ctrl" => 29,
            "shift" => 42,
            "alt" => 56,
            "logo" => 125,
            other => anyhow::bail!("no evdev keycode mapping for modifier '{other}'"),
        };
        if !modifier_codes.contains(&code) {
            modifier_codes.push(code);
        }
    }
    let keycode = key_to_evdev(key)
        .ok_or_else(|| anyhow::anyhow!("no evdev keycode mapping for key '{key}' (libei path)"))?;
    modifier_codes.retain(|&code| code != keycode);
    let mut transitions = Vec::with_capacity(modifier_codes.len() * 2 + 2);
    transitions.extend(modifier_codes.iter().copied().map(Press));
    transitions.push(Press(keycode));
    transitions.push(Release(keycode));
    transitions.extend(modifier_codes.iter().rev().copied().map(Release));
    let presses = (modifier_codes.len() as u64).saturating_add(1);
    Ok((transitions, presses))
}

#[cfg(feature = "portal-input")]
fn libei_hotkey(req: Request<'_>, mods: &[String], key: &str) -> anyhow::Result<()> {
    let (transitions, presses) = libei_hotkey_transitions(mods, key)?;
    let baseline = kwin_gate::passed_baseline(req);
    libei::Input::Keys(transitions).send(req).inspect(|()| {
        kwin_gate::note_expected_key_presses(req, baseline, presses);
    })
}

/// Map cua key names to Linux evdev keycodes for the libei `press_key` path
/// (libei emulates raw evdev, not X keysyms). Mirrors [`key_to_keysym`] but
/// emits `linux/input-event-codes.h` values. Returns `None` for keys with no
/// known mapping so the caller can fail loudly.
fn key_to_evdev(key: &str) -> Option<u32> {
    let code = match key.to_lowercase().as_str() {
        "ctrl" | "control" => 29, // KEY_LEFTCTRL
        "alt" => 56,              // KEY_LEFTALT
        "shift" => 42,            // KEY_LEFTSHIFT
        "super" | "meta" | "cmd" | "command" | "win" | "windows" => 125, // KEY_LEFTMETA

        "enter" | "return" => 28,        // KEY_ENTER
        "tab" => 15,                     // KEY_TAB
        "esc" | "escape" => 1,           // KEY_ESC
        "space" => 57,                   // KEY_SPACE
        "backspace" => 14,               // KEY_BACKSPACE
        "delete" | "del" => 111,         // KEY_DELETE
        "up" => 103,                     // KEY_UP
        "down" => 108,                   // KEY_DOWN
        "left" => 105,                   // KEY_LEFT
        "right" => 106,                  // KEY_RIGHT
        "home" => 102,                   // KEY_HOME
        "end" => 107,                    // KEY_END
        "pageup" | "page_up" => 104,     // KEY_PAGEUP
        "pagedown" | "page_down" => 109, // KEY_PAGEDOWN
        // Raw evdev shortcuts need physical punctuation keys too (e.g. Ctrl+,).
        // Shifted symbols require an explicit Shift modifier; mapping them to
        // an unshifted key here would silently emit a different shortcut.
        "-" | "minus" | "dash" => 12,            // KEY_MINUS
        "=" | "equal" | "equals" => 13,          // KEY_EQUAL
        "[" | "bracketleft" => 26,               // KEY_LEFTBRACE
        "]" | "bracketright" => 27,              // KEY_RIGHTBRACE
        ";" | "semicolon" => 39,                 // KEY_SEMICOLON
        "'" | "apostrophe" | "quoteright" => 40, // KEY_APOSTROPHE
        "`" | "grave" | "quoteleft" => 41,       // KEY_GRAVE
        "\\" | "backslash" => 43,                // KEY_BACKSLASH
        "," | "comma" => 51,                     // KEY_COMMA
        "." | "period" | "dot" => 52,            // KEY_DOT
        "/" | "slash" => 53,                     // KEY_SLASH
        // Letters a-z. evdev codes follow the QWERTY scancode layout, not the
        // alphabet, so each is listed explicitly (linux/input-event-codes.h).
        "a" => 30, // KEY_A
        "b" => 48, // KEY_B
        "c" => 46, // KEY_C
        "d" => 32, // KEY_D
        "e" => 18, // KEY_E
        "f" => 33, // KEY_F
        "g" => 34, // KEY_G
        "h" => 35, // KEY_H
        "i" => 23, // KEY_I
        "j" => 36, // KEY_J
        "k" => 37, // KEY_K
        "l" => 38, // KEY_L
        "m" => 50, // KEY_M
        "n" => 49, // KEY_N
        "o" => 24, // KEY_O
        "p" => 25, // KEY_P
        "q" => 16, // KEY_Q
        "r" => 19, // KEY_R
        "s" => 31, // KEY_S
        "t" => 20, // KEY_T
        "u" => 22, // KEY_U
        "v" => 47, // KEY_V
        "w" => 17, // KEY_W
        "x" => 45, // KEY_X
        "y" => 21, // KEY_Y
        "z" => 44, // KEY_Z
        // Digits. KEY_1=2 .. KEY_9=10, KEY_0=11 (input-event-codes.h).
        "1" => 2,  // KEY_1
        "2" => 3,  // KEY_2
        "3" => 4,  // KEY_3
        "4" => 5,  // KEY_4
        "5" => 6,  // KEY_5
        "6" => 7,  // KEY_6
        "7" => 8,  // KEY_7
        "8" => 9,  // KEY_8
        "9" => 10, // KEY_9
        "0" => 11, // KEY_0
        // Function keys. KEY_F1=59 .. KEY_F10=68, then KEY_F11=87, KEY_F12=88.
        "f1" => 59,
        "f2" => 60,
        "f3" => 61,
        "f4" => 62,
        "f5" => 63,
        "f6" => 64,
        "f7" => 65,
        "f8" => 66,
        "f9" => 67,
        "f10" => 68,
        "f11" => 87,
        "f12" => 88,
        _ => return None,
    };
    Some(code)
}

// ── Nested cua-compositor injection ────────────────────────────────────────
//
// When cua-driver's nested compositor is `cua-compositor` (our patched wlroots,
// see nix/cua-driver/compositor/), it exposes a line-protocol control socket at
// $CUA_INJECT_SOCKET for what stock Wayland forbids: focus-FREE per-surface
// keyboard injection and MULTI-cursor pointer injection, routed by stable PID
// when available and xdg app_id only as a fallback. These helpers speak that
// protocol.
//
// The protocol is a simple line-based v1 exchange with per-command
// acknowledgement: the client sends `INJECT_PROTO_HELLO` and the compositor
// echoes it (or replies `err ...`), then every command line is answered by
// exactly one `ok` / `err <reason>` line. The client fails on a protocol
// mismatch, a read timeout, an EOF, or any compositor error line — an
// acknowledgement is transport evidence only, not proof the target changed.

/// Version banner exchanged at connect time: the client sends this line and the
/// compositor must echo it back verbatim to confirm both speak v1.
const INJECT_PROTO_HELLO: &str = "cua-inject v1";

/// The exact named keys the nested compositor's `k` command can emit — the
/// whitelist in `cua_key_named` (cua_compositor_patch.py). Compared
/// case-insensitively, matching the compositor's `strcasecmp`.
const INJECT_NAMED_KEYS: &[&str] = &[
    "enter",
    "return",
    "tab",
    "escape",
    "esc",
    "backspace",
    "space",
    "up",
    "down",
    "left",
    "right",
    "f1",
    "f2",
    "f3",
    "f4",
    "f5",
    "f6",
    "f7",
    "f8",
    "f9",
    "f10",
    "f11",
    "f12",
];

/// The control socket path, when running against the nested cua-compositor.
pub fn inject_socket_path() -> Option<String> {
    std::env::var("CUA_INJECT_SOCKET")
        .ok()
        .filter(|s| !s.is_empty())
}

/// True when input should be routed through the nested cua-compositor's control
/// socket (focus-free / multi-cursor) rather than wtype / virtual-pointer.
pub fn is_inject_mode() -> bool {
    inject_socket_path().is_some()
}

/// Desktop input follows the nested compositor's current keyboard focus.
/// `q` reports the focused client's PID even when the queried PID is absent.
fn inject_focused_pid(req: Request<'_>) -> anyhow::Result<u32> {
    use anyhow::Context as _;
    if let Some(target) = req.target {
        return Ok(target.pid);
    }
    InjectSocket::open(req)?
        .request("q 0")?
        .strip_prefix("state ")
        .and_then(|line| line.split_once(' '))
        .and_then(|(pid, _)| pid.parse::<u32>().ok())
        .filter(|pid| (1..=i32::MAX as u32).contains(pid))
        .context("foreground_unavailable: cua-compositor has no focused client")
}

fn inject_scroll_axis(direction: &str) -> anyhow::Result<(u32, f64)> {
    match direction.to_ascii_lowercase().as_str() {
        "up" => Ok((0, -15.0)),
        "down" | "page" => Ok((0, 15.0)),
        "left" => Ok((1, -15.0)),
        "right" => Ok((1, 15.0)),
        _ => anyhow::bail!("unsupported cua-compositor scroll direction {direction:?}"),
    }
}

/// Desktop wheel lines for the nested compositor. The compositor hit-tests
/// the point against its scene, the same as a desktop click; AT-SPI has no
/// stacking order for this compositor, so the driver must not pick a window.
fn inject_scroll_desktop_lines(
    x: i32,
    y: i32,
    direction: &str,
    amount: u32,
) -> anyhow::Result<Vec<String>> {
    let (axis, value) = inject_scroll_axis(direction)?;
    Ok(vec![
        format!("e {x} {y} {axis} {value:.1}");
        amount.max(1) as usize
    ])
}

fn inject_scroll_desktop(
    req: Request<'_>,
    x: i32,
    y: i32,
    direction: &str,
    amount: u32,
) -> anyhow::Result<()> {
    inject_send(req, &inject_scroll_desktop_lines(x, y, direction, amount)?)
}

/// Desktop drag lines for the nested compositor: move to `from`, press,
/// `steps` motions toward `to` ending on it, release there. The compositor
/// hit-tests the press like a desktop click and keeps the motions and the
/// release on the pressed surface.
fn inject_drag_desktop_lines(
    from: (i32, i32),
    to: (i32, i32),
    steps: u32,
    btn: u32,
) -> Vec<String> {
    let n = steps.clamp(1, MAX_DRAG_STEPS);
    let mut lines = vec![
        format!("n {} {}", from.0, from.1),
        format!("p {} {} {btn} 1", from.0, from.1),
    ];
    lines.extend((1..=n).map(|s| {
        let t = f64::from(s) / f64::from(n);
        let x = f64::from(from.0) + (f64::from(to.0) - f64::from(from.0)) * t;
        let y = f64::from(from.1) + (f64::from(to.1) - f64::from(from.1)) * t;
        format!("n {} {}", x.round() as i64, y.round() as i64)
    }));
    lines.push(format!("p {} {} {btn} 0", to.0, to.1));
    lines
}

/// Send [`inject_drag_desktop_lines`] spread over `duration_ms`. A failed
/// line after the press still sends the release, so no button stays held.
fn inject_drag_desktop(
    req: Request<'_>,
    from: (i32, i32),
    to: (i32, i32),
    steps: u32,
    duration_ms: u64,
    btn: u32,
) -> anyhow::Result<()> {
    let lines = inject_drag_desktop_lines(from, to, steps, btn);
    let [start, press, motions @ .., release] = lines.as_slice() else {
        unreachable!()
    };
    let gap = std::time::Duration::from_millis(duration_ms / (lines.len() - 1) as u64);
    InjectSocket::open(req)?.gesture(|socket| {
        socket.end = req.deadline(
            std::time::Duration::from_millis(duration_ms) + std::time::Duration::from_secs(5),
        );
        socket.send(start)?;
        req.pause(gap);
        socket.press(press, release.clone())?;
        req.pause(gap);
        for motion in motions {
            socket.send(motion)?;
            req.pause(gap);
        }
        Ok(())
    })
}

/// Reject any character the nested compositor cannot type before it reaches the
/// wire. The compositor's chartab (`cua_init_keymap`) only covers printable
/// ASCII (`0x20..=0x7E`) plus newline and tab; anything else — Unicode, other
/// control bytes — would be silently dropped, so fail loudly instead.
fn validate_injectable_text(text: &str) -> anyhow::Result<()> {
    for ch in text.chars() {
        let ok = ch == '\n' || ch == '\t' || (ch.is_ascii() && !ch.is_ascii_control());
        if !ok {
            anyhow::bail!(
                "cua-compositor cannot type {ch:?}: only printable ASCII plus newline and tab \
                 are supported in the v1 injection protocol"
            );
        }
    }
    Ok(())
}

/// Reject any key name outside the compositor's named-key whitelist before
/// sending. Mirrors `cua_key_named`; unsupported names must fail here rather
/// than being silently ignored by the compositor.
fn validate_injectable_key(key: &str) -> anyhow::Result<()> {
    let normalized = key.trim().to_ascii_lowercase();
    if INJECT_NAMED_KEYS.contains(&normalized.as_str()) {
        Ok(())
    } else {
        anyhow::bail!(
            "cua-compositor does not support key {key:?}; supported keys: {}",
            INJECT_NAMED_KEYS.join(", ")
        );
    }
}

fn validate_injectable_hotkey(keys: &[String]) -> anyhow::Result<(String, String)> {
    let (key, modifiers) = keys
        .split_last()
        .ok_or_else(|| anyhow::anyhow!("cua-compositor hotkey requires a non-modifier key"))?;
    let key = key.trim().to_ascii_lowercase();
    if !(key.len() == 1 && key.is_ascii()) && !INJECT_NAMED_KEYS.contains(&key.as_str()) {
        anyhow::bail!("cua-compositor does not support hotkey key {key:?}");
    }
    let mut normalized = Vec::with_capacity(modifiers.len());
    for modifier in modifiers {
        let modifier = modifier.trim().to_ascii_lowercase();
        let canonical = match modifier.as_str() {
            "ctrl" | "control" => "ctrl",
            "shift" => "shift",
            "alt" | "option" => "alt",
            "meta" | "super" | "win" | "cmd" => "meta",
            _ => anyhow::bail!("cua-compositor does not support modifier {modifier:?}"),
        };
        normalized.push(canonical);
    }
    if normalized.is_empty() {
        anyhow::bail!("cua-compositor hotkey requires at least one modifier");
    }
    Ok((normalized.join(","), key))
}

/// Interpret the compositor's handshake reply. Accepts only the verbatim v1
/// banner; a compositor `err ...` line or anything else is a protocol mismatch.
fn parse_inject_hello(line: &str) -> anyhow::Result<()> {
    let trimmed = line.trim();
    if trimmed == INJECT_PROTO_HELLO {
        Ok(())
    } else if let Some(reason) = trimmed.strip_prefix("err") {
        anyhow::bail!(
            "cua-compositor rejected the v1 handshake:{}",
            if reason.trim().is_empty() {
                String::new()
            } else {
                format!(" {}", reason.trim())
            }
        )
    } else {
        anyhow::bail!(
            "cua-compositor protocol mismatch: expected {INJECT_PROTO_HELLO:?}, got {trimmed:?}"
        )
    }
}

/// Interpret a single per-command acknowledgement line. `ok` succeeds; `err
/// <reason>` and any unrecognised line fail.
fn parse_inject_reply(line: &str) -> anyhow::Result<()> {
    let trimmed = line.trim();
    if trimmed == "ok" {
        Ok(())
    } else if let Some(reason) = trimmed.strip_prefix("err") {
        let reason = reason.trim();
        if reason.is_empty() {
            anyhow::bail!("cua-compositor rejected the command");
        }
        anyhow::bail!("cua-compositor rejected the command: {reason}")
    } else {
        anyhow::bail!("unexpected cua-compositor response: {trimmed:?}")
    }
}

/// Read one newline-terminated response line, mapping timeout and EOF to clear
/// errors so the caller never blocks forever on an unresponsive compositor.
fn read_inject_line(reader: &mut impl std::io::BufRead) -> anyhow::Result<String> {
    let mut line = String::new();
    let n = reader.read_line(&mut line).map_err(|e| {
        if matches!(
            e.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ) {
            anyhow::anyhow!("cua-compositor did not respond within the timeout")
        } else {
            anyhow::anyhow!("cua-compositor read failed: {e}")
        }
    })?;
    if n == 0 {
        anyhow::bail!("cua-compositor closed the connection before responding");
    }
    Ok(line)
}

/// One v1 conversation. Check each acknowledgement before sending another
/// event, and keep only the releases for presses already put on this socket.
struct InjectSocket<'a> {
    req: Request<'a>,
    path: String,
    held: std::collections::VecDeque<String>,
    reader: std::io::BufReader<std::os::unix::net::UnixStream>,
    end: std::time::Instant,
}

impl<'a> InjectSocket<'a> {
    fn open(req: Request<'a>) -> anyhow::Result<Self> {
        let path =
            inject_socket_path().ok_or_else(|| anyhow::anyhow!("CUA_INJECT_SOCKET not set"))?;
        Self::connect(req, path)
    }

    fn connect(req: Request<'a>, path: String) -> anyhow::Result<Self> {
        // The nested compositor may still be starting.
        let by = req.deadline(std::time::Duration::from_secs(3));
        loop {
            if req.action.is_some_and(|action| action.is_abandoned()) {
                anyhow::bail!("input cancelled before connecting to the compositor");
            }
            match compositor_peer::connect_unix(
                path.as_ref(),
                by.saturating_duration_since(std::time::Instant::now()),
            ) {
                Ok(stream) => {
                    req.fence(&stream)?;
                    let mut socket = Self {
                        req,
                        path,
                        held: Default::default(),
                        reader: std::io::BufReader::new(stream),
                        end: req.deadline(std::time::Duration::from_secs(5)),
                    };
                    socket.handshake()?;
                    return Ok(socket);
                }
                Err(_) if std::time::Instant::now() < by => {
                    req.pause(std::time::Duration::from_millis(50))
                }
                Err(_) => anyhow::bail!("could not connect to inject socket {path}"),
            }
        }
    }

    fn handshake(&mut self) -> anyhow::Result<()> {
        self.write(INJECT_PROTO_HELLO)?;
        parse_inject_hello(&self.reply()?)
    }

    fn remaining(&self) -> anyhow::Result<std::time::Duration> {
        let remaining = self
            .end
            .saturating_duration_since(std::time::Instant::now());
        anyhow::ensure!(
            !remaining.is_zero(),
            "cua-compositor did not respond within the timeout"
        );
        Ok(remaining)
    }

    fn write(&self, line: &str) -> anyhow::Result<()> {
        use std::io::Write;
        let mut stream = self.reader.get_ref();
        stream.set_write_timeout(Some(self.remaining()?))?;
        writeln!(stream, "{line}")?;
        Ok(())
    }

    fn reply(&mut self) -> anyhow::Result<String> {
        self.reader
            .get_ref()
            .set_read_timeout(Some(self.remaining()?))?;
        read_inject_line(&mut self.reader)
    }

    fn request(&mut self, line: &str) -> anyhow::Result<String> {
        self.req.admit(|| self.write(line))??;
        self.reply()
    }

    fn send(&mut self, line: &str) -> anyhow::Result<()> {
        parse_inject_reply(&self.request(line)?)
    }

    fn press(&mut self, down: &str, release: String) -> anyhow::Result<()> {
        self.req.admit(|| self.write(down))??;
        // The press may have landed even if its acknowledgement never arrives.
        self.held.push_back(release);
        let reply = self.reply()?;
        if reply.starts_with("err ") {
            self.held.pop_back();
        }
        parse_inject_reply(&reply)
    }

    fn release(&mut self) -> anyhow::Result<()> {
        while let Some(line) = self.held.front() {
            self.write(line)?;
            self.held.pop_front();
            parse_inject_reply(&self.reply()?)?;
        }
        Ok(())
    }

    fn gesture(mut self, run: impl FnOnce(&mut Self) -> anyhow::Result<()>) -> anyhow::Result<()> {
        let result = run(&mut self).and_then(|()| self.release());
        // Abandonment shuts down the fenced socket. A fresh connection can
        // send only the button-ups not yet written, never retry the gesture.
        if !self.held.is_empty() {
            if let Err(error) = self.finish_releases() {
                tracing::warn!(%error, "could not release injected buttons");
            }
        }
        result
    }

    fn finish_releases(&mut self) -> anyhow::Result<()> {
        self.end = std::time::Instant::now() + crate::interaction::CLEANUP_CAP;
        use std::os::fd::AsRawFd as _;
        let cleanup = compositor_peer::connect_unix(self.path.as_ref(), self.remaining()?)?;
        anyhow::ensure!(
            compositor_peer::peer_pid(self.reader.get_ref().as_raw_fd())?
                == compositor_peer::peer_pid(cleanup.as_raw_fd())?,
            "compositor changed during button release"
        );
        self.reader = std::io::BufReader::new(cleanup);
        self.handshake()?;
        self.release()
    }
}

fn inject_send(req: Request<'_>, lines: &[String]) -> anyhow::Result<()> {
    let mut socket = InjectSocket::open(req)?;
    lines.iter().try_for_each(|line| socket.send(line))
}

/// One `g <pid>` reply from the nested compositor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct InjectGeometry {
    /// Rebases AT-SPI `Window` coordinates into output coordinates.
    accessibility_offset: (i32, i32),
    /// Top-left of the window's root surface in the output.
    origin: (i32, i32),
    /// The xdg window geometry size. GTK's AT-SPI frame also counts its
    /// client-side shadow, so only this size matches the captured window.
    /// Compositor builds that predate it omit it.
    size: Option<(u32, u32)>,
}

fn parse_inject_geometry(line: &str) -> anyhow::Result<InjectGeometry> {
    let fields = line.split_whitespace().collect::<Vec<_>>();
    if fields.first() == Some(&"geometry") && matches!(fields.len(), 5 | 7) {
        let size = match fields.get(5..7) {
            Some([width, height]) => {
                let size: (u32, u32) = (width.parse()?, height.parse()?);
                anyhow::ensure!(
                    size.0 > 0 && size.1 > 0,
                    "cua-compositor reported an empty window geometry"
                );
                Some(size)
            }
            _ => None,
        };
        return Ok(InjectGeometry {
            accessibility_offset: (fields[1].parse()?, fields[2].parse()?),
            origin: (fields[3].parse()?, fields[4].parse()?),
            size,
        });
    }
    if let Some(reason) = line.trim().strip_prefix("err") {
        anyhow::bail!("cua-compositor geometry query failed: {}", reason.trim());
    }
    anyhow::bail!(
        "unexpected cua-compositor geometry response: {:?}",
        line.trim()
    )
}

fn inject_geometry(pid: u32) -> Option<InjectGeometry> {
    if !is_inject_mode() || pid == 0 {
        return None;
    }
    let reply = InjectSocket::open(Request::default())
        .ok()?
        .request(&format!("g {pid}"))
        .ok()?;
    parse_inject_geometry(&reply).ok()
}

/// Return the offset that rebases native Wayland accessibility coordinates into
/// the nested compositor's root-surface/output coordinate space.
pub fn inject_accessibility_offset(pid: u32) -> Option<(i32, i32)> {
    inject_geometry(pid).map(|geometry| geometry.accessibility_offset)
}

/// Replace an AT-SPI window rectangle with the one the nested compositor
/// places and captures.
fn apply_inject_geometry(window: &mut WindowInfo, geometry: InjectGeometry) {
    (window.x, window.y) = geometry.origin;
    if let Some((width, height)) = geometry.size {
        window.width = width;
        window.height = height;
    }
}

/// Resolve a window_id to its xdg app_id via the stable identity registry that
/// [`list_windows`] populates (falling back to sway IPC / AT-SPI through
/// [`identity_for`]) — the nested cua-compositor injection protocol addresses
/// windows by app_id. Returns `None` when no identity is registered or the
/// resolved app_id is empty, so callers can surface a clear error.
pub fn app_id_for_window(window_id: u64) -> Option<String> {
    identity_for(window_id)
        .map(|identity| identity.app_id)
        .filter(|s| !s.is_empty())
}

/// Resolve the WM_CLASS-equivalent (instance, class) pair for a window. On
/// X11 reads `WM_CLASS`; on Wayland reuses [`app_id_for_window`] and returns
/// `(app_id, app_id)` — the closest analogue, since foreign-toplevel exposes
/// a single app_id and not the X11 instance/class split. Used by terminal
/// emulator detection on `is_terminal_window` so Ghostty / kitty / alacritty
/// are recognised on Wayland too.
pub fn wm_class_dispatch(window_id: u64) -> Option<(String, String)> {
    if is_wayland() {
        let app = app_id_for_window(window_id)?;
        return Some((app.clone(), app));
    }
    crate::x11::wm_class_for_window(window_id)
}

fn to_hex(s: &str) -> String {
    s.bytes().map(|b| format!("{b:02x}")).collect()
}

/// Sentinel error when a window_id has no registered cua-compositor identity.
fn no_app_id(window_id: u64) -> anyhow::Error {
    anyhow::anyhow!(
        "no known cua-compositor app_id for window {window_id}; call list_windows first so its \
         Wayland identity is registered"
    )
}

// A Chromium renderer may own the toplevel. The compositor verifies
// the PID or descendant against the client before delivering input.
fn inject_app(pid: u32) -> anyhow::Result<String> {
    anyhow::ensure!(pid > 0, "cua-compositor target pid must be positive");
    Ok(format!("root:{pid}"))
}

/// Resolve the strongest target token understood by the private nested
/// compositor. AT-SPI window IDs are synthetic on Wayland, but its process ID
/// is the same credential the compositor observes on the owning wl_client.
/// Fall back to app_id for clients whose accessibility metadata has no PID.
pub(crate) fn inject_target_for_window(
    window_id: u64,
    atspi: &[WindowInfo],
) -> anyhow::Result<String> {
    let direct_pid = atspi
        .iter()
        .find(|window| window.xid == window_id)
        .and_then(|window| window.pid);
    if let Some(pid) =
        direct_pid.or_else(|| unique_atspi_pid_for_identity(&identity_for(window_id)?, atspi))
    {
        return Ok(format!("pid:{pid}"));
    }
    app_id_for_window(window_id).ok_or_else(|| no_app_id(window_id))
}

/// Correlate a connection-local native toplevel with its AT-SPI process. Exact
/// titles are the same bridge used by window enumeration; requiring one unique
/// PID prevents a shared toolkit app_id from silently selecting another app.
fn unique_atspi_pid_for_identity(
    identity: &ToplevelIdentity,
    windows: &[WindowInfo],
) -> Option<u32> {
    if identity.title.is_empty() {
        return None;
    }
    let mut pids = windows
        .iter()
        .filter(|window| window.title == identity.title)
        .filter_map(|window| window.pid)
        .collect::<Vec<_>>();
    pids.sort_unstable();
    pids.dedup();
    (pids.len() == 1).then(|| pids[0])
}

/// Focus-free type into the window's surface (no focus change). Rejects any
/// character the compositor cannot emit before touching the socket.
pub fn inject_type_text(req: Request<'_>, target_pid: u32, text: &str) -> anyhow::Result<()> {
    validate_injectable_text(text)?;
    let app = inject_app(target_pid)?;
    inject_send(req, &[format!("t {app} {}", to_hex(text))])
}

/// Focus-free named-key press into the window's surface. Rejects any key
/// outside the compositor's whitelist before touching the socket.
pub fn inject_press_key(req: Request<'_>, target_pid: u32, key: &str) -> anyhow::Result<()> {
    validate_injectable_key(key)?;
    let app = inject_app(target_pid)?;
    inject_send(req, &[format!("k {app} {}", key.trim())])
}

/// Focus-free modifier chord into the target surface.
pub fn inject_hotkey(req: Request<'_>, target_pid: u32, keys: &[String]) -> anyhow::Result<()> {
    let (modifiers, key) = validate_injectable_hotkey(keys)?;
    let app = inject_app(target_pid)?;
    inject_send(req, &[format!("h {app} {modifiers} {key}")])
}

/// Focus-free wheel/axis input at one target-local point.
pub fn inject_scroll(
    req: Request<'_>,
    target_pid: u32,
    x: f64,
    y: f64,
    direction: &str,
    amount: u32,
) -> anyhow::Result<()> {
    let app = inject_app(target_pid)?;
    let (axis, value) = inject_scroll_axis(direction)?;
    let mut lines = vec![format!("m {app} 0 {x:.1} {y:.1}")];
    lines.extend((0..amount.max(1)).map(|_| format!("a {app} 0 {axis} {value:.1}")));
    inject_send(req, &lines)
}

/// Focus-free click into the window's surface via the nested cua-compositor.
/// Coordinates are window-local, matching the rest of the inject protocol.
pub fn inject_click(
    req: Request<'_>,
    target_pid: u32,
    x: f64,
    y: f64,
    count: u32,
    button: u8,
) -> anyhow::Result<()> {
    let app = inject_app(target_pid)?;
    let btn = evdev_pointer_button(button);
    InjectSocket::open(req)?.gesture(|socket| {
        let point = format!("m {app} 0 {x:.1} {y:.1}");
        for i in 0..count.max(1) {
            // Give the compositor a frame boundary between clicks.
            if i > 0 {
                socket.send(&point)?;
            }
            socket.send(&point)?;
            socket.press(&format!("b {app} 0 {btn} 1"), format!("b {app} 0 {btn} 0"))?;
            socket.release()?;
        }
        Ok(())
    })
}

/// A single pointer drag for `inject_parallel_drags`: window-local waypoints,
/// driven by cursor `idx` so several run concurrently on one window.
pub struct InjectDrag {
    pub app_id: String,
    pub idx: usize,
    pub x_button: u8,
    pub path: Vec<(f64, f64)>,
    pub steps: usize,
}

/// Run N pointer drags concurrently on their target windows: each cursor presses
/// at its start, glides through its (interleaved) waypoints, and releases. This
/// is true multi-cursor — each `idx` is an independent cursor in the compositor.
pub fn inject_parallel_drags(req: Request<'_>, drags: &[InjectDrag]) -> anyhow::Result<()> {
    if drags.is_empty() {
        return Ok(());
    }
    let paths = drags
        .iter()
        .map(|d| crate::input::DragPath::new(&d.path))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let max_steps = drags
        .iter()
        .map(|d| d.steps.max(1))
        .max()
        .unwrap_or_default();
    InjectSocket::open(req)?.gesture(|socket| {
        for d in drags {
            let (x, y) = d.path[0];
            socket.send(&format!("m {} {} {x:.1} {y:.1}", d.app_id, d.idx))?;
            let button = format!(
                "b {} {} {}",
                d.app_id,
                d.idx,
                evdev_pointer_button(d.x_button)
            );
            socket.press(&format!("{button} 1"), format!("{button} 0"))?;
        }
        for s in 1..=max_steps {
            for (d, path) in drags.iter().zip(&paths) {
                let (x, y) = path.at(s as f64 / d.steps.max(1) as f64);
                socket.send(&format!("m {} {} {x:.1} {y:.1}", d.app_id, d.idx))?;
            }
        }
        Ok(())
    })
}

/// Focus-free single drag using the same per-surface path as parallel drags.
pub fn inject_drag(
    req: Request<'_>,
    target_pid: u32,
    from: (f64, f64),
    to: (f64, f64),
    steps: usize,
    x_button: u8,
) -> anyhow::Result<()> {
    let app_id = inject_app(target_pid)?;
    inject_parallel_drags(
        req,
        &[InjectDrag {
            app_id,
            idx: 0,
            x_button,
            path: vec![from, to],
            steps,
        }],
    )
}

fn wayland_atspi_windows(filter_pid: Option<u32>) -> Vec<WindowInfo> {
    reconcile_wayland_atspi_windows(crate::atspi::list_windows(filter_pid))
}

fn wayland_atspi_windows_checked(filter_pid: Option<u32>) -> anyhow::Result<Vec<WindowInfo>> {
    Ok(reconcile_wayland_atspi_windows(
        crate::atspi::list_windows_checked(filter_pid)?,
    ))
}

fn reconcile_wayland_atspi_windows(mut windows: Vec<WindowInfo>) -> Vec<WindowInfo> {
    // Toolkits can retain their default placement after the compositor moved them.
    if !windows.is_empty() {
        if let Some(tree) = window_tree::snapshot() {
            for window in &mut windows {
                window_tree::reconcile(&tree, window);
            }
        }
    }
    if is_inject_mode() {
        for window in &mut windows {
            if let Some(pid) = window.pid {
                if let Some(geometry) = inject_geometry(pid) {
                    apply_inject_geometry(window, geometry);
                }
            }
        }
    }
    windows
}

/// Compositor geometry is in logical coordinates. Unknown placements
/// have an empty rectangle, never a guessed origin or stacking order.
fn window_info(
    xid: u64,
    pid: Option<u32>,
    app_name: String,
    title: String,
    is_on_screen: bool,
    (x, y, width, height): (i32, i32, u32, u32),
) -> WindowInfo {
    WindowInfo {
        xid,
        pid,
        app_name,
        title,
        is_on_screen,
        z_index: None,
        x,
        y,
        width,
        height,
    }
}

/// Windows listed through ext-foreign-toplevel-list when the compositor can
/// also copy each one by its handle. Callers handle Sway (which keeps its
/// IPC-attested container ids) first, and the cua compositor / Umbriel keep
/// their own targets, so none of those switch.
fn ext_capture_listing() -> Option<Vec<WindowInfo>> {
    if is_inject_mode() || umbriel_ipc::is_session() {
        return None;
    }
    let windows = match ext_toplevel::list_capturable_windows() {
        Ok(windows) => windows?,
        Err(error) => {
            tracing::debug!("ext toplevel capture listing unavailable: {error:#}");
            return None;
        }
    };
    // wlroots activation still resolves a window by title and app_id.
    for window in &windows {
        ids().name(window.xid, &window.title, &window.app_name);
    }
    (!windows.is_empty()).then_some(windows)
}

fn apply_pid_filter(mut windows: Vec<WindowInfo>, filter_pid: Option<u32>) -> Vec<WindowInfo> {
    if let Some(pid) = filter_pid {
        windows.retain(|window| window.pid == Some(pid));
    }
    windows
}

type Listing = (Vec<WindowInfo>, Option<String>);

/// Fallible window enumeration: native Wayland when available, else X11.
///
/// Propagates real compositor, helper, AT-SPI, and X11 enumeration failures as
/// `Err` instead of collapsing them to an empty list, so security-critical
/// guards (such as [`crate::security_prompt`]) fail closed.
pub fn list_windows_checked(filter_pid: Option<u32>) -> anyhow::Result<Vec<WindowInfo>> {
    list_windows_checked_with_note(filter_pid).map(|(windows, _)| windows)
}

fn check_missing_wayland_display() -> Option<String> {
    use crate::wayland_display::{
        classify_display_env, missing_display_message, IpcSocketState, MissingDisplayContext,
        WaylandCompositor, WaylandDisplayState,
    };
    use std::path::Path;

    if !crate::desktop::wayland_opted_in() {
        return None;
    }
    let wayland_display = std::env::var_os("WAYLAND_DISPLAY");
    let display_state = classify_display_env(wayland_display.as_deref());
    if display_state == WaylandDisplayState::Present {
        return None;
    }
    let injected = std::env::var("CUA_INJECT_SOCKET")
        .ok()
        .is_some_and(|value| !value.is_empty());
    if injected {
        return None;
    }
    let session_type = std::env::var("XDG_SESSION_TYPE").ok();
    if session_type
        .as_deref()
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("x11"))
    {
        return None;
    }
    let non_empty = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    let probe_env_socket =
        |name| non_empty(name).map(|value| compositor_peer::probe_ipc_socket(Path::new(&value)));
    let hyprland_state = non_empty("HYPRLAND_INSTANCE_SIGNATURE").map(|_| {
        hyprland::ipc_path().map_or(IpcSocketState::Inconclusive, |path| {
            compositor_peer::probe_ipc_socket(&path)
        })
    });
    let current_desktop = std::env::var("XDG_CURRENT_DESKTOP").ok();
    let session_desktop = std::env::var("XDG_SESSION_DESKTOP").ok();
    let desktop_session = std::env::var("DESKTOP_SESSION").ok();
    let ctx = MissingDisplayContext {
        wayland_opted_in: true,
        wayland_display: display_state,
        wayland_socket_set: std::env::var_os("WAYLAND_SOCKET").is_some(),
        injected: false,
        display_set: non_empty("DISPLAY").is_some(),
        session_type: session_type.as_deref(),
        desktop_vars: [
            current_desktop.as_deref(),
            session_desktop.as_deref(),
            desktop_session.as_deref(),
        ],
        ipc_sockets: [
            (WaylandCompositor::Niri, probe_env_socket("NIRI_SOCKET")),
            (WaylandCompositor::Hyprland, hyprland_state),
            (WaylandCompositor::Sway, probe_env_socket("SWAYSOCK")),
            (
                WaylandCompositor::Umbriel,
                probe_env_socket("UMBRIEL_SOCKET"),
            ),
        ],
    };
    missing_display_message(&ctx)
}

/// Like [`list_windows_checked`], also returning an optional plain-text note
/// (for example when native KWin enumeration falls back to the read-only KWin
/// helper because of a desktop-entry mismatch).
pub(crate) fn list_windows_checked_with_note(
    filter_pid: Option<u32>,
) -> anyhow::Result<(Vec<WindowInfo>, Option<String>)> {
    use Backend::*;
    if let Some(message) = check_missing_wayland_display() {
        anyhow::bail!("{message}");
    }
    let native = is_wayland();
    // Dedicated IPC owns the ID namespace once recognized. In particular,
    // a nested niri can inherit a Hyprland environment, and Sway IDs must
    // take precedence over connection-local foreign toplevel handles.
    let adapters: &[Backend] = if native {
        &[Niri, Hyprland, Umbriel, Gnome, KWin, Sway, Ext, Wlr]
    } else {
        &[X11]
    };
    let full_since = filter_pid.is_none().then(std::time::Instant::now);
    let result = crate::routes::first_route("window enumeration", adapters, |adapter| {
        Outcome::optional(adapter.windows(filter_pid))
    })?;
    if native {
        remember_listed_windows(&result.0, full_since);
    }
    Ok(result)
}

impl Backend {
    fn windows(self, pid: Option<u32>) -> anyhow::Result<Option<Listing>> {
        use anyhow::Context as _;
        let (windows, note) = match self {
            Self::Niri if niri::is_session() => {
                let ws = niri::list_windows().context("niri window enumeration unavailable")?;
                (
                    ws.into_iter()
                        .map(|w| {
                            let bounds = w
                                .placement
                                .map(|p| (p.rect.x, p.rect.y, p.rect.width, p.rect.height))
                                .unwrap_or_default();
                            window_info(w.id, w.pid, w.app_id, w.title, w.on_screen, bounds)
                        })
                        .collect(),
                    None,
                )
            }
            Self::Hyprland if hyprland::is_session() => {
                let ws =
                    hyprland::list_windows().context("Hyprland window enumeration unavailable")?;
                (
                    ws.into_iter()
                        .map(|w| {
                            window_info(
                                w.address,
                                Some(w.pid),
                                w.app_id,
                                w.title,
                                w.visible,
                                (w.x, w.y, w.width, w.height),
                            )
                        })
                        .collect(),
                    None,
                )
            }
            Self::Umbriel if umbriel_ipc::is_session() => {
                let ws = umbriel_ipc::list_windows_result()
                    .context("Umbriel window enumeration unavailable")?;
                (
                    ws.into_iter()
                        .map(|w| {
                            window_info(
                                w.id,
                                Some(w.pid),
                                w.app_id,
                                w.title,
                                w.visible,
                                (w.x, w.y, w.width, w.height),
                            )
                        })
                        .collect(),
                    None,
                )
            }
            Self::Gnome => return Ok(shell_helper::list_windows_checked(pid)?.map(|ws| (ws, None))),
            Self::KWin => match kwin_windows()? {
                Some(listing) => listing,
                None => return Ok(None),
            },
            Self::Sway => {
                let Some(sway) = sway_ipc::list_windows_checked()
                    .context("Sway IPC window enumeration unavailable")?
                else {
                    return Ok(None);
                };
                let ws = list_windows_with_sway(Some(&sway))
                    .context("Sway/wlroots window enumeration unavailable")?;
                return Ok(Some((foreign_windows(ws, pid, Self::Sway), None)));
            }
            Self::Ext => {
                return Ok(
                    ext_capture_listing().map(|ws| (foreign_windows(ws, pid, Backend::Ext), None))
                )
            }
            Self::Wlr => return Ok(Some((generic_windows(pid)?, None))),
            Self::X11 => {
                return Ok(Some((
                    crate::x11::list_windows_checked(pid)
                        .context("X11 window enumeration unavailable")?,
                    None,
                )))
            }
            _ => return Ok(None),
        };
        Ok(Some((apply_pid_filter(windows, pid), note)))
    }
}

fn kwin_windows() -> anyhow::Result<Option<Listing>> {
    let failure = if kwin_capture::may_be_session() && kwin_access::allowed() {
        match kwin_capture::list_windows() {
            Ok(ws) => {
                kwin_capture::mark_session_recognized();
                return Ok(Some((ws, None)));
            }
            Err(error) => Some(error),
        }
    } else {
        None
    };
    let hint = |error: &anyhow::Error| {
        kwin_capture::is_protocol_unavailable(error)
            .then(kwin_access::enumeration_fallback_hint)
            .flatten()
    };
    if let Some(ws) = kwin_helper::list_window_infos_checked()? {
        kwin_capture::mark_session_recognized();
        let note = failure.and_then(|error| {
            let hint = hint(&error);
            tracing::warn!("KWin window enumeration unavailable ({error:#}); fell back to the read-only KWin helper. {}", hint.as_deref().unwrap_or_default());
            hint.map(|hint| crate::kwin_registration::helper_fallback_note(&hint))
        });
        return Ok(Some((ws, note)));
    }
    if let Some(error) = failure {
        if kwin_capture::is_confirmed_session() {
            let context = crate::kwin_registration::append_hint(
                "KWin window enumeration unavailable",
                hint(&error).as_deref(),
            );
            tracing::warn!("{context}: {error:#}");
            return Err(error.context(context));
        }
        tracing::debug!("KWin window enumeration unavailable: {error:#}");
    }
    Ok(None)
}

fn generic_windows(pid: Option<u32>) -> anyhow::Result<Vec<WindowInfo>> {
    match list_windows_with_sway(Some(&[])) {
        Ok(ws) if !ws.is_empty() => Ok(foreign_windows(ws, pid, Backend::Wlr)),
        Ok(_) => {
            // An empty supported list is still a successful observation.
            let ws = ext_toplevel::list_windows().unwrap_or_else(|error| {
                tracing::debug!(
                    "ext toplevel fallback unavailable after empty wlr list: {error:#}"
                );
                Vec::new()
            });
            Ok(foreign_windows(ws, pid, Backend::Ext))
        }
        Err(wlr) if wlr.is::<ProtocolUnsupported>() => match ext_toplevel::list_windows() {
            Ok(ws) => Ok(foreign_windows(ws, pid, Backend::Ext)),
            Err(ext) => {
                let error =
                    anyhow::anyhow!("wlr provider failed ({wlr}); ext provider failed ({ext})");
                if !ext.is::<ProtocolUnsupported>() || session().foreign_toplevel {
                    return Err(error);
                }
                fallback_windows(pid, error)
            }
        },
        Err(error) => Err(error.context("wlroots window enumeration unavailable")),
    }
}

/// A native list may have no pid metadata. Read AT-SPI at most once for
/// both the title join and the fallback when that join cannot resolve it.
fn foreign_windows(mut ws: Vec<WindowInfo>, pid: Option<u32>, source: Backend) -> Vec<WindowInfo> {
    session().foreign_toplevel = true;
    let mut accessible = None;
    if !ws.is_empty() {
        if source != Backend::Ext {
            let atspi = wayland_atspi_windows(pid);
            let injected = is_inject_mode();
            ws = enrich_native_windows(ws, &atspi, injected);
            if source == Backend::Wlr
                && !injected
                && ws
                    .iter()
                    .any(|w| w.pid.is_none() && !w.app_name.trim().is_empty())
            {
                ext_toplevel::correlate_unmatched_wlr_windows(
                    &mut ws,
                    pid.is_none().then_some(atspi.as_slice()),
                );
            }
            accessible = Some(atspi);
        }
        let Some(pid) = pid else { return ws };
        if let Some(matches) = native_windows_for_pid(ws, pid) {
            return matches;
        }
    }
    let atspi = accessible.unwrap_or_else(|| wayland_atspi_windows(pid));
    if atspi.is_empty() {
        crate::x11::list_windows(pid)
    } else {
        atspi
    }
}

fn fallback_windows(
    filter_pid: Option<u32>,
    native_error: anyhow::Error,
) -> anyhow::Result<Vec<WindowInfo>> {
    use anyhow::Context as _;
    tracing::debug!(
        "native Wayland protocols unavailable ({native_error}); trying AT-SPI registry"
    );
    let atspi_ws = wayland_atspi_windows_checked(filter_pid).map_err(|atspi_error| {
        anyhow::anyhow!("{native_error}; AT-SPI window enumeration failed ({atspi_error:#})")
    })?;
    // On hybrid Wayland sessions without either foreign-toplevel
    // protocol (e.g. GNOME without the helper extension), combine
    // XWayland clients (real XID + geometry) with native AT-SPI
    // frames whose pid X11 did not expose (#1978).
    //
    // Caveats for the merged AT-SPI entries: they carry a synthetic
    // (non-X11) xid and zero geometry (x/y/w/h = 0), like the
    // wlroots AT-SPI fallback — so `bring_to_front` /
    // `screenshot_window` / pixel translation against them error
    // cleanly rather than acting. Dedup is per-pid, so the rare app
    // owning both an XWayland window and a separate native-Wayland
    // toplevel lists only the XWayland one.
    let mut ws = if std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty()) {
        crate::x11::list_windows_checked(filter_pid)
            .context("XWayland window enumeration unavailable")?
    } else {
        Vec::new()
    };
    let seen: HashSet<u32> = ws.iter().filter_map(|w| w.pid).collect();
    let already_covered = filter_pid.is_some_and(|p| seen.contains(&p));
    if !already_covered {
        merge_atspi_windows(&mut ws, &seen, atspi_ws);
    }
    Ok(ws)
}

/// Collect an unfiltered snapshot of generic Wayland foreign-toplevel windows
/// (`ext_foreign_toplevel_list_v1` or `zwlr_foreign_toplevel_manager_v1`) paired
/// with the full AT-SPI top-level window list, matching the provider priority
/// of [`list_windows_checked_with_note`].
///
/// Returns `None` when native Wayland is inactive, a compositor-specific IPC or
/// helper adapter owns enumeration, neither foreign-toplevel protocol is
/// advertised (never falling back to AT-SPI-only enumeration), or any required
/// query fails or returns an incomplete snapshot.
pub(crate) fn generic_foreign_toplevel_snapshot(
    window_id: u64,
) -> Option<crate::wayland_browser_cardinality::GenericToplevelSnapshot> {
    use crate::wayland_browser_cardinality::{
        select_generic_toplevels, AtspiWindow, ForeignToplevel, GenericToplevelSnapshot,
        RawToplevelListing, ToplevelProbe,
    };

    if !is_wayland() || check_missing_wayland_display().is_some() {
        return None;
    }
    if niri::is_session()
        || hyprland::is_session()
        || umbriel_ipc::is_session()
        || is_inject_mode()
        || kwin_capture::is_confirmed_session()
        || kwin_capture::knows_window(window_id)
    {
        return None;
    }
    if !matches!(shell_helper::list_windows_checked(None), Ok(None)) {
        return None;
    }
    if !matches!(kwin_windows(), Ok(None)) {
        return None;
    }
    if !matches!(sway_ipc::list_windows_checked(), Ok(None)) {
        return None;
    }

    let toplevels = select_generic_toplevels(
        || match ext_toplevel::list_raw_toplevels(true) {
            Ok(Some(listing)) => ToplevelProbe::Listing(listing),
            Ok(None) => ToplevelProbe::NotApplicable,
            Err(error) if error.is::<ProtocolUnsupported>() => ToplevelProbe::Unsupported,
            Err(error) => {
                tracing::debug!("ext toplevel capture cardinality listing failed: {error:#}");
                ToplevelProbe::Failed
            }
        },
        || match list_windows_with_sway(Some(&[])) {
            Ok(windows) => {
                let toplevels = windows
                    .into_iter()
                    .map(|window| {
                        let title = undecorated_native_title(&window).to_owned();
                        ForeignToplevel {
                            xid: window.xid,
                            app_id: window.app_name,
                            title,
                        }
                    })
                    .collect();
                ToplevelProbe::Listing(RawToplevelListing {
                    toplevels,
                    complete: true,
                })
            }
            Err(error) if error.is::<ProtocolUnsupported>() => ToplevelProbe::Unsupported,
            Err(error) => {
                tracing::debug!("wlroots foreign-toplevel cardinality listing failed: {error:#}");
                ToplevelProbe::Failed
            }
        },
        || match ext_toplevel::list_raw_toplevels(false) {
            Ok(Some(listing)) => ToplevelProbe::Listing(listing),
            Ok(None) => ToplevelProbe::NotApplicable,
            Err(error) if error.is::<ProtocolUnsupported>() => ToplevelProbe::Unsupported,
            Err(error) => {
                tracing::debug!("ext toplevel cardinality listing failed: {error:#}");
                ToplevelProbe::Failed
            }
        },
    )?;

    if toplevels.is_empty() {
        return Some(GenericToplevelSnapshot {
            toplevels,
            atspi_windows: Vec::new(),
        });
    }

    let atspi_windows = wayland_atspi_windows_checked(None)
        .ok()?
        .into_iter()
        .map(|window| AtspiWindow {
            pid: window.pid,
            app_name: window.app_name,
            title: window.title,
        })
        .collect();
    Some(GenericToplevelSnapshot {
        toplevels,
        atspi_windows,
    })
}

/// Window-enumeration dispatcher: native Wayland when available, else X11.
pub fn list_windows_dispatch(filter_pid: Option<u32>) -> Vec<WindowInfo> {
    match list_windows_checked(filter_pid) {
        Ok(windows) => windows,
        Err(error) => {
            tracing::warn!("window enumeration unavailable: {error:#}");
            Vec::new()
        }
    }
}

fn merge_atspi_windows(
    windows: &mut Vec<WindowInfo>,
    x11_pids: &std::collections::HashSet<u32>,
    atspi_windows: Vec<WindowInfo>,
) {
    for window in atspi_windows {
        // XWayland apps appear in both lists; keep the X11 entry (real XID +
        // geometry) and retain every native frame whose pid X11 did not expose.
        if window.pid.is_none_or(|pid| !x11_pids.contains(&pid)) {
            windows.push(window);
        }
    }
}

fn enrich_native_windows(
    mut native: Vec<WindowInfo>,
    atspi: &[WindowInfo],
    adopt_atspi_ids: bool,
) -> Vec<WindowInfo> {
    let mut claimed = std::collections::HashSet::new();
    for window in &mut native {
        if window.pid.is_some() {
            continue;
        }
        let native_title = undecorated_native_title(window);
        let title_match = atspi.iter().enumerate().find_map(|(index, candidate)| {
            (!claimed.contains(&index)
                && !native_title.is_empty()
                && candidate.title == native_title)
                .then_some(index)
        });
        let app_match = title_match.or_else(|| {
            let matches = atspi
                .iter()
                .enumerate()
                .filter(|(index, candidate)| {
                    !claimed.contains(index)
                        && !window.app_name.is_empty()
                        && candidate.app_name == window.app_name
                })
                .map(|(index, _)| index)
                .collect::<Vec<_>>();
            (matches.len() == 1).then(|| matches[0])
        });
        let Some(index) = app_match else { continue };
        claimed.insert(index);
        let candidate = &atspi[index];
        window.pid = candidate.pid;
        if adopt_atspi_ids {
            window.xid = candidate.xid;
            ids().name(
                window.xid,
                undecorated_native_title(window),
                &window.app_name,
            );
        }
        if window.width == 0 || window.height == 0 {
            window.x = candidate.x;
            window.y = candidate.y;
            window.width = candidate.width;
            window.height = candidate.height;
        }
        if adopt_atspi_ids {
            if let Some(pid) = candidate.pid {
                if let Some(geometry) = inject_geometry(pid) {
                    apply_inject_geometry(window, geometry);
                }
            }
        }
        window.is_on_screen = candidate.is_on_screen;
    }
    native
}

fn undecorated_native_title(window: &WindowInfo) -> &str {
    if window.app_name.is_empty() {
        return &window.title;
    }
    let suffix = format!(" [{}]", window.app_name);
    window.title.strip_suffix(&suffix).unwrap_or(&window.title)
}

/// Return native records only when they contain a real match for a pid-scoped
/// request. Ext records whose AT-SPI merge left pid unknown must not suppress
/// the later AT-SPI and X11 fallback providers.
fn native_windows_for_pid(windows: Vec<WindowInfo>, pid: u32) -> Option<Vec<WindowInfo>> {
    let matching: Vec<_> = windows
        .into_iter()
        .filter(|window| window.pid == Some(pid))
        .collect();
    (!matching.is_empty()).then_some(matching)
}

/// Snapshot of which wlroots manager globals the running compositor advertises.
/// Used by the `health_report` Wayland backend probe to distinguish a working
/// session from one missing screencopy or virtual-pointer support.
#[derive(Default, Clone, Debug)]
pub struct WaylandManagers {
    pub foreign_toplevel: bool,
    pub screencopy: bool,
    pub virtual_pointer: bool,
    pub wl_shm: bool,
    /// Staging `ext-image-copy-capture-v1` manager — sway 1.10+, labwc
    /// 0.8+, KDE 6.2+, GNOME mutter 47+.
    pub ext_image_copy_capture: bool,
    /// Companion `ext-output-image-capture-source-v1` source manager —
    /// required to capture a `wl_output` via the staging protocol.
    pub ext_output_image_capture_source: bool,
}

/// Perform a single registry roundtrip and report which of the manager
/// interfaces the doctor cares about advertise themselves. Returns `Err` only
/// when we can't even open a Wayland connection — a successful connect with
/// no managers still resolves to an all-false snapshot.
pub fn probe_managers() -> anyhow::Result<WaylandManagers> {
    let conn = Connection::connect_to_env()?;
    let mut queue = conn.new_event_queue::<State>();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());
    let mut state = State::default();
    queue.roundtrip(&mut state)?;
    // Reuse the existing State for wlroots managers, then do a parallel
    // probe for staging ext-image-copy-capture interfaces by walking the
    // raw registry events (no binding required — we only need presence).
    let ext_probe = probe_ext_interfaces().unwrap_or_default();
    Ok(WaylandManagers {
        foreign_toplevel: state.manager.is_some(),
        screencopy: state.scrcopy_manager.is_some(),
        virtual_pointer: state.vptr_manager.is_some(),
        wl_shm: state.shm.is_some(),
        ext_image_copy_capture: ext_probe.image_copy_capture,
        ext_output_image_capture_source: ext_probe.output_image_capture_source,
    })
}

#[derive(Default, Clone, Copy, Debug)]
struct ExtInterfaceProbe {
    image_copy_capture: bool,
    output_image_capture_source: bool,
}

/// Probe registry for `ext-image-copy-capture-v1` + companion source manager
/// presence without binding them. Cheap (one roundtrip) and side-effect
/// free.
fn probe_ext_interfaces() -> anyhow::Result<ExtInterfaceProbe> {
    let conn = Connection::connect_to_env()?;
    let mut queue = conn.new_event_queue::<ExtProbeState>();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());
    let mut state = ExtProbeState::default();
    queue.roundtrip(&mut state)?;
    Ok(state.probe)
}

#[derive(Default)]
struct ExtProbeState {
    probe: ExtInterfaceProbe,
}

impl Dispatch<wl_registry::WlRegistry, ()> for ExtProbeState {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { interface, .. } = event {
            match interface.as_str() {
                "ext_image_copy_capture_manager_v1" => {
                    state.probe.image_copy_capture = true;
                }
                "ext_output_image_capture_source_manager_v1" => {
                    state.probe.output_image_capture_source = true;
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod output_transform_tests {
    use super::{logical_output_size, orient, Backend};

    #[test]
    fn logical_output_size_swaps_axes_for_quarter_turns() {
        assert_eq!(logical_output_size((2560, 1080), 0), (2560, 1080));
        assert_eq!(logical_output_size((2560, 1080), 1), (1080, 2560));
        assert_eq!(logical_output_size((2560, 1080), 2), (2560, 1080));
        assert_eq!(logical_output_size((2560, 1080), 3), (1080, 2560));
        assert_eq!(logical_output_size((2560, 1080), 5), (1080, 2560));
    }

    #[test]
    fn capture_rotation_follows_the_output_transform() {
        let red = image::Rgba([255, 0, 0, 255]);
        let blue = image::Rgba([0, 0, 255, 255]);
        let img = image::RgbaImage::from_fn(2, 1, |x, _| if x == 0 { red } else { blue });
        let rotate = |transform| orient(img.clone(), transform, Backend::Hyprland);
        assert_eq!(rotate(0).unwrap(), img);
        let quarter = rotate(1).unwrap();
        assert_eq!(quarter.dimensions(), (1, 2));
        assert_eq!(
            (*quarter.get_pixel(0, 0), *quarter.get_pixel(0, 1)),
            (red, blue)
        );
        let half = rotate(2).unwrap();
        assert_eq!((*half.get_pixel(0, 0), *half.get_pixel(1, 0)), (blue, red));
        let three = rotate(3).unwrap();
        assert_eq!(three.dimensions(), (1, 2));
        assert_eq!(
            (*three.get_pixel(0, 0), *three.get_pixel(0, 1)),
            (blue, red)
        );
        assert!(rotate(5).is_err());
    }

    #[test]
    fn niri_capture_undoes_flipped_output_transforms() {
        // Native frame: red above blue, as a nested niri's Flipped180 winit
        // output delivers an upright window with red at its top.
        let mut img = image::RgbaImage::new(2, 2);
        let (red, blue) = (image::Rgba([255, 0, 0, 255]), image::Rgba([0, 0, 255, 255]));
        img.put_pixel(0, 0, red);
        img.put_pixel(1, 1, blue);
        let flip = |transform| orient(img.clone(), transform, Backend::Niri);
        let flipped180 = flip(6).unwrap();
        assert_eq!(
            (*flipped180.get_pixel(0, 1), *flipped180.get_pixel(1, 0)),
            (red, blue)
        );
        let flipped = flip(4).unwrap();
        assert_eq!(
            (*flipped.get_pixel(1, 0), *flipped.get_pixel(0, 1)),
            (red, blue)
        );
        assert_eq!(flip(0).unwrap(), img);
        assert_eq!(
            flip(5).unwrap_err().to_string(),
            "niri output transform 5 is not supported for capture"
        );
    }
}

#[cfg(test)]
mod tests {
    /// Paced text is refused whole, as unpaced text is, so a retry can't type
    /// its start twice.
    #[test]
    fn paced_text_with_a_late_control_character_types_nothing() {
        let error = super::type_text_focused_paced(
            crate::input::Request::default(),
            "abc\u{8}",
            std::time::Duration::ZERO,
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            error,
            "foreground_unavailable: control character U+0008 cannot be typed; nothing was typed"
        );
    }

    #[test]
    fn a_refusal_after_some_text_went_out_does_not_say_nothing_was_typed() {
        let refusal = super::text_keys::refused("no keyboard for a line break");
        assert_eq!(
            super::stopped_after(1, 2, &refusal).to_string(),
            "type_text stopped after 1 of 2 characters: foreground_unavailable: no keyboard for a line break"
        );
    }

    /// A point past the pointer space is clamped onto another pixel; the
    /// niri gate must see that rather than admit the clamped point.
    #[test]
    fn clamped_points_are_not_reached() {
        // The lane's 1280x720 logical output at scale 1.5.
        assert!(super::pointer_reaches(0, 0, 1280, 720, 100, 719));
        assert!(!super::pointer_reaches(0, 0, 1280, 720, 100, 750));
        assert!(!super::pointer_reaches(0, 0, 1280, 720, -1, 10));
        assert!(super::pointer_reaches(-100, 0, 2773, 1080, -100, 0));
    }

    #[test]
    fn niri_never_recovers_input_through_libei() {
        let pointed: anyhow::Result<()> = super::libei_recovery(
            true,
            || anyhow::bail!("{}: none bound", super::NO_VPTR_MARKER),
            #[cfg(feature = "portal-input")]
            || panic!("libei must not run under niri"),
        );
        assert_eq!(
            pointed.unwrap_err().to_string(),
            format!(
                "foreground_unavailable: {}: none bound; under niri the libei/portal fallback is refused because it is not attested",
                super::NO_VPTR_MARKER
            )
        );
    }

    #[test]
    fn a_nested_keyboard_send_borrows_only_its_own_requests_target() {
        let req = super::Request {
            target: Some(cua_driver_core::desktop_state::Window { pid: 7, id: 42 }),
            ..Default::default()
        };
        assert_eq!(super::inject_focused_pid(req).unwrap(), 7);
        assert!(super::Request::default().target.is_none());
    }

    #[test]
    fn a_chord_letter_names_its_key_in_either_case() {
        assert_eq!(super::chord_keysym("A"), "a");
        assert_eq!(super::chord_keysym("enter"), "Return");
        assert_eq!(super::chord_keysym("F5"), "F5");
    }

    #[test]
    fn a_niri_that_stops_answering_ends_the_round_trip_at_its_deadline() {
        // A compositor end that reads nothing and answers nothing.
        let (client, _server) = std::os::unix::net::UnixStream::pair().unwrap();
        let connection = super::Connection::from_socket(client).unwrap();
        let mut queue = connection.new_event_queue::<super::State>();
        let mut state = super::State::default();
        let started = std::time::Instant::now();
        let stalled = super::bounded_roundtrip(
            &connection,
            &mut queue,
            &mut state,
            started + std::time::Duration::from_millis(200),
        )
        .unwrap_err();
        assert_eq!(
            stalled.to_string(),
            "niri did not answer a Wayland round trip in time"
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn a_gesture_stops_at_the_first_refused_event_and_reports_the_partial_effect() {
        // The first press of a double click closes the target window, which
        // uncovers another one under the point: the second press must not
        // reach it, and the error must not read as "nothing was delivered".
        let mut target_open = true;
        let mut delivered = 0;
        let stopped = super::gated_events(
            &mut target_open,
            2,
            ("click", "presses"),
            |_| Ok(()),
            |open| {
                anyhow::ensure!(*open, "foreground_unavailable: layout changed");
                Ok(())
            },
            |open, _| {
                delivered += 1;
                *open = false;
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(delivered, 1);
        assert_eq!(
            stopped.to_string(),
            "click stopped after 1 of 2 presses: foreground_unavailable: layout changed"
        );
        assert_eq!(crate::input::foreground::error_code(&stopped), None);

        // A refusal before the first event still means no effect.
        let mut delivered = 0;
        let refused = super::gated_events(
            &mut (),
            5,
            ("scroll", "ticks"),
            |_| Ok(()),
            |_| anyhow::bail!("foreground_unavailable: layout changed"),
            |_, _| {
                delivered += 1;
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(delivered, 0);
        assert_eq!(
            crate::input::foreground::error_code(&refused),
            Some(crate::input::foreground::CODE_UNAVAILABLE)
        );
    }

    #[test]
    fn a_target_that_closes_while_the_pointer_re_aims_gets_no_further_press() {
        // The first press makes the target close itself a moment later,
        // while the pause and motion before the second press run: the check
        // must see that, not the state from before the gap.
        let mut target_open = true;
        let mut presses = 0;
        let stopped = super::gated_events(
            &mut target_open,
            3,
            ("click", "presses"),
            |open| {
                *open = false;
                Ok(())
            },
            |open| {
                anyhow::ensure!(*open, "foreground_unavailable: niri window 7 closed");
                Ok(())
            },
            |_, _| {
                presses += 1;
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(presses, 1);
        assert_eq!(
            stopped.to_string(),
            "click stopped after 1 of 3 presses: foreground_unavailable: niri window 7 closed"
        );
    }

    #[test]
    fn a_drag_sends_at_most_the_advertised_steps_and_ends_on_its_endpoint() {
        // `steps` comes from the caller, after the button is already down.
        let path = super::drag_path((0, 0), (100, 50), u32::MAX, (100, 50), |x, y| {
            (x as u32, y as u32)
        });
        assert_eq!(path.len(), 201);
        let points: Vec<_> = path.collect();
        assert_eq!(points[99], (50, 25));
        assert_eq!(points.last(), Some(&(100, 50)));
        let path = super::drag_path((0, 0), (10, 0), 0, (10, 0), |x, y| (x as u32, y as u32));
        assert_eq!(path.collect::<Vec<_>>(), [(10, 0), (10, 0)]);
    }

    #[test]
    fn a_drag_between_opposite_coordinate_extremes_aims_every_point() {
        // The path is interpolated after the press, so its arithmetic must
        // not overflow for any pair of points the caller can pass.
        let (min, max) = (i32::MIN, i32::MAX);
        let mut aimed = Vec::new();
        let path = super::drag_path((min, max), (max, min), 2, (0, 0), |x, y| {
            aimed.push((x, y));
            (0, 0)
        });
        assert_eq!(path.count(), 3);
        assert_eq!(aimed, [(-1, -1), (max, min)]);
    }

    #[test]
    fn a_drag_whose_layout_changes_mid_path_releases_and_reports_how_far_it_got() {
        // The press rescales the output: the remaining motions would land
        // elsewhere, so the drag releases the button instead of finishing.
        #[derive(Default)]
        struct Held {
            moved: Vec<(u32, u32)>,
            released: bool,
        }
        let mut held = Held::default();
        let stopped = super::held_motions(
            &mut held,
            [(10, 10), (20, 10), (30, 10)].into_iter(),
            |held| {
                anyhow::ensure!(
                    held.moved.len() < 2,
                    "foreground_unavailable: the niri pointer space changed"
                );
                Ok(())
            },
            |held, point| {
                held.moved.push(point);
                Ok(())
            },
            |held| {
                held.released = true;
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(held.moved, [(10, 10), (20, 10)]);
        assert!(held.released);
        assert_eq!(
            stopped.to_string(),
            "drag stopped after 2 of 3 motions, and the button was released: \
             foreground_unavailable: the niri pointer space changed"
        );
        assert_eq!(crate::input::foreground::error_code(&stopped), None);
    }

    #[test]
    fn an_output_added_while_settling_refuses_the_pointer_input() {
        super::pointer_space_holds((0, 0, 854, 480), (0, 0, 854, 480)).unwrap();
        // The session scaled for one output; a second one doubles the extent,
        // so (350, 80) would land near (700, 80).
        assert_eq!(
            super::pointer_space_holds((0, 0, 854, 480), (0, 0, 1707, 480))
                .unwrap_err()
                .to_string(),
            "foreground_unavailable: the niri pointer space changed from (0, 0, 854, 480) to (0, 0, 1707, 480); take a new screenshot"
        );
    }

    /// The pointer always moves before a desktop click or scroll, even when
    /// it already sits on the target pixel (corners and 1-pixel outputs too).
    #[test]
    fn approach_pixel_is_a_different_pixel_on_the_output() {
        assert_eq!(super::approach_pixel(640, 1280), 639);
        assert_eq!(super::approach_pixel(0, 1280), 1);
        assert_eq!(super::approach_pixel(1279, 1280), 1278);
        assert_eq!(
            super::approach_pixel(0, 1),
            0,
            "a 1-pixel output has nowhere else"
        );
    }

    mod vptr_output_mode_tests {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixStream;

        use super::super::*;

        const MODE_CURRENT: u32 = 0x1;
        const MODE_PREFERRED: u32 = 0x2;

        #[derive(Clone, Debug)]
        struct OutputSpec {
            name: &'static str,
            transform: i32,
            modes: Vec<(u32, i32, i32)>,
        }

        #[derive(Debug, PartialEq, Eq)]
        enum VptrReq {
            MotionAbsolute {
                x: u32,
                y: u32,
                x_extent: u32,
                y_extent: u32,
            },
            Button {
                button: u32,
                state: u32,
            },
            Frame,
            Destroy,
        }

        fn push_string(out: &mut Vec<u8>, s: &str) {
            let bytes = s.as_bytes();
            let padded = (bytes.len() + 4) & !3;
            out.extend_from_slice(&((bytes.len() + 1) as u32).to_ne_bytes());
            out.extend_from_slice(bytes);
            out.resize(out.len() + padded - bytes.len(), 0);
        }

        fn message(object: u32, opcode: u16, payload: &[u8]) -> Vec<u8> {
            let size = (8 + payload.len()) as u32;
            let mut out = Vec::with_capacity(size as usize);
            out.extend_from_slice(&object.to_ne_bytes());
            out.extend_from_slice(&((size << 16) | u32::from(opcode)).to_ne_bytes());
            out.extend_from_slice(payload);
            out
        }

        fn global_event(registry: u32, name: u32, interface: &str, version: u32) -> Vec<u8> {
            let mut payload = Vec::new();
            payload.extend_from_slice(&name.to_ne_bytes());
            push_string(&mut payload, interface);
            payload.extend_from_slice(&version.to_ne_bytes());
            message(registry, 0, &payload)
        }

        fn output_geometry_event(output: u32, transform: i32) -> Vec<u8> {
            let mut payload = Vec::new();
            for v in [0i32, 0, 309, 174, 0] {
                payload.extend_from_slice(&v.to_ne_bytes());
            }
            push_string(&mut payload, "Test");
            push_string(&mut payload, "Panel");
            payload.extend_from_slice(&transform.to_ne_bytes());
            message(output, 0, &payload)
        }

        fn output_mode_event(output: u32, flags: u32, width: i32, height: i32) -> Vec<u8> {
            let mut payload = Vec::with_capacity(16);
            payload.extend_from_slice(&flags.to_ne_bytes());
            payload.extend_from_slice(&width.to_ne_bytes());
            payload.extend_from_slice(&height.to_ne_bytes());
            payload.extend_from_slice(&60_000i32.to_ne_bytes());
            message(output, 1, &payload)
        }

        fn output_name_event(output: u32, name: &str) -> Vec<u8> {
            let mut payload = Vec::new();
            push_string(&mut payload, name);
            message(output, 4, &payload)
        }

        fn word(bytes: &[u8], index: usize) -> u32 {
            let start = index * 4;
            u32::from_ne_bytes(bytes[start..start + 4].try_into().unwrap())
        }

        fn serve(
            mut stream: UnixStream,
            outputs: Vec<OutputSpec>,
            late_modes: Vec<(u32, i32, i32)>,
        ) -> Vec<VptrReq> {
            let mut globals: Vec<(&str, u32)> =
                vec![("wl_seat", 7), ("zwlr_virtual_pointer_manager_v1", 2)];
            for _ in &outputs {
                globals.push(("wl_output", 4));
            }
            let mut registry = 0u32;
            let mut vptr_mgr = 0u32;
            let mut vptr = 0u32;
            let mut primary_output = 0u32;
            let mut next_output = outputs.into_iter();
            let mut pending = Vec::new();
            let mut buffer = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut recorded = Vec::new();
            let mut syncs = 0usize;
            loop {
                while buffer.len() < 8 || buffer.len() < (word(&buffer, 1) >> 16) as usize {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => return recorded,
                        Ok(read) => buffer.extend_from_slice(&chunk[..read]),
                    }
                }
                let size = (word(&buffer, 1) >> 16) as usize;
                let req: Vec<u8> = buffer.drain(..size).collect();
                let (object, opcode) = (word(&req, 0), word(&req, 1) & 0xffff);
                match (object, opcode) {
                    (1, 0) => {
                        syncs += 1;
                        if syncs == 6 && primary_output != 0 {
                            for &(flags, width, height) in &late_modes {
                                pending.extend(output_mode_event(
                                    primary_output,
                                    flags,
                                    width,
                                    height,
                                ));
                            }
                            if !late_modes.is_empty() {
                                pending.extend(message(primary_output, 2, &[]));
                            }
                        }
                        let cb = word(&req, 2);
                        pending.extend(message(cb, 0, &0u32.to_ne_bytes()));
                        pending.extend(message(1, 1, &cb.to_ne_bytes()));
                        if stream.write_all(&pending).is_err() {
                            return recorded;
                        }
                        pending.clear();
                    }
                    (1, 1) => {
                        registry = word(&req, 2);
                        for (idx, (iface, version)) in globals.iter().enumerate() {
                            pending.extend(global_event(registry, idx as u32 + 1, iface, *version));
                        }
                    }
                    (obj, 0) if obj == registry => {
                        let name = word(&req, 2) as usize - 1;
                        let new_id = word(&req, req.len() / 4 - 1);
                        match globals[name].0 {
                            "zwlr_virtual_pointer_manager_v1" => vptr_mgr = new_id,
                            "wl_output" => {
                                if let Some(spec) = next_output.next() {
                                    if primary_output == 0 {
                                        primary_output = new_id;
                                    }
                                    pending.extend(output_name_event(new_id, spec.name));
                                    pending.extend(output_geometry_event(new_id, spec.transform));
                                    for (flags, width, height) in spec.modes {
                                        pending.extend(output_mode_event(
                                            new_id, flags, width, height,
                                        ));
                                    }
                                    pending.extend(message(new_id, 3, &1i32.to_ne_bytes()));
                                    pending.extend(message(new_id, 2, &[]));
                                }
                            }
                            _ => {}
                        }
                    }
                    (obj, 0) if obj == vptr_mgr => {
                        vptr = word(&req, 3);
                    }
                    (obj, 1) if obj == vptr => {
                        recorded.push(VptrReq::MotionAbsolute {
                            x: word(&req, 3),
                            y: word(&req, 4),
                            x_extent: word(&req, 5),
                            y_extent: word(&req, 6),
                        });
                    }
                    (obj, 2) if obj == vptr => {
                        recorded.push(VptrReq::Button {
                            button: word(&req, 3),
                            state: word(&req, 4),
                        });
                    }
                    (obj, 4) if obj == vptr => recorded.push(VptrReq::Frame),
                    (obj, 8) if obj == vptr => recorded.push(VptrReq::Destroy),
                    _ => {}
                }
            }
        }

        fn snapshot_without_pointer() -> DesktopSnapshot {
            DesktopSnapshot {
                frame: DesktopFrame {
                    x: 0,
                    y: 0,
                    width: 1366,
                    height: 768,
                    scale: 1.0,
                    outputs: Vec::new(),
                },
                pointer: None,
            }
        }

        #[test]
        fn virtual_pointer_keeps_current_mode_when_trailing_non_current_modes_arrive() {
            // Mir emits every connector mode in order, marking only the active
            // mode with `current` (e.g. 1366x768 followed by smaller modes down
            // to 640x480). Ignoring the flag would shrink the extent to 640x480
            // and clamp clicks in a right-hand window onto the screen edge.
            let outputs = vec![OutputSpec {
                name: "eDP-1",
                transform: 0,
                modes: vec![
                    (MODE_CURRENT | MODE_PREFERRED, 1366, 768),
                    (0, 1280, 720),
                    (0, 1024, 768),
                    (0, 800, 600),
                    (0, 640, 480),
                ],
            }];
            let (client, server) = UnixStream::pair().unwrap();
            let compositor = std::thread::spawn(move || serve(server, outputs, Vec::new()));
            let conn = Connection::from_socket(client).unwrap();
            let snap = snapshot_without_pointer();
            let mut sess = open_vptr_session_on(
                crate::input::Request::default(),
                conn,
                false,
                None,
                Some(&snap),
            )
            .unwrap();
            assert_eq!((sess.output_w, sess.output_h), (1366, 768));
            assert_eq!(sess.abs(1078, 252), (1078, 252));
            assert_eq!(sess.abs(1208, 452), (1208, 452));
            assert_eq!(sess.abs(1008, 392), (1008, 392));

            let (px, py) = sess.abs(1078, 252);
            sess.point_at(crate::input::Request::default(), px, py)
                .unwrap();
            sess.press(crate::input::Request::default(), BTN_LEFT)
                .unwrap();
            sess.release(BTN_LEFT).unwrap();
            sess.finish().unwrap();

            let recorded = compositor.join().unwrap();
            assert_eq!(
                recorded,
                vec![
                    VptrReq::MotionAbsolute {
                        x: 1077,
                        y: 252,
                        x_extent: 1366,
                        y_extent: 768,
                    },
                    VptrReq::Frame,
                    VptrReq::MotionAbsolute {
                        x: 1078,
                        y: 252,
                        x_extent: 1366,
                        y_extent: 768,
                    },
                    VptrReq::Frame,
                    VptrReq::Button {
                        button: BTN_LEFT,
                        state: 1,
                    },
                    VptrReq::Frame,
                    VptrReq::Button {
                        button: BTN_LEFT,
                        state: 0,
                    },
                    VptrReq::Frame,
                    VptrReq::Destroy,
                ]
            );
        }

        #[test]
        fn virtual_pointer_ignores_non_current_and_empty_modes_and_applies_mode_switches() {
            let outputs = vec![OutputSpec {
                name: "eDP-1",
                transform: 1,
                modes: vec![
                    (MODE_PREFERRED, 1920, 1080),
                    (MODE_CURRENT, 1366, 768),
                    (MODE_CURRENT, 0, 768),
                    (0, 640, 480),
                ],
            }];
            let late_modes = vec![(0, 800, 600), (MODE_CURRENT, 1280, 720), (0, 640, 480)];
            let (client, server) = UnixStream::pair().unwrap();
            let compositor = std::thread::spawn(move || serve(server, outputs, late_modes));
            let conn = Connection::from_socket(client).unwrap();
            let snap = snapshot_without_pointer();
            let mut sess = open_vptr_session_on(
                crate::input::Request::default(),
                conn,
                false,
                None,
                Some(&snap),
            )
            .unwrap();
            assert_eq!((sess.output_w, sess.output_h), (768, 1366));

            sess.sync().unwrap();
            assert_eq!((sess.state.output_w, sess.state.output_h), (720, 1280));
            sess.finish().unwrap();
            compositor.join().unwrap();
        }

        #[test]
        fn secondary_output_mode_and_transform_do_not_clobber_primary_output() {
            let outputs = vec![
                OutputSpec {
                    name: "eDP-1",
                    transform: 0,
                    modes: vec![(MODE_CURRENT | MODE_PREFERRED, 1366, 768)],
                },
                OutputSpec {
                    name: "HDMI-1",
                    transform: 1,
                    modes: vec![(MODE_CURRENT, 640, 480)],
                },
            ];
            let (client, server) = UnixStream::pair().unwrap();
            let compositor = std::thread::spawn(move || serve(server, outputs, Vec::new()));
            let conn = Connection::from_socket(client).unwrap();
            let snap = snapshot_without_pointer();
            let sess = open_vptr_session_on(
                crate::input::Request::default(),
                conn,
                false,
                None,
                Some(&snap),
            )
            .unwrap();
            assert_eq!((sess.output_w, sess.output_h), (1366, 768));
            assert_eq!(sess.state.output_transform, 0);
            assert_eq!(sess.state.output_name.as_deref(), Some("eDP-1"));
            let names: Vec<_> = sess
                .state
                .outputs
                .iter()
                .map(|(_, name)| name.as_deref())
                .collect();
            assert_eq!(names, vec![Some("eDP-1"), Some("HDMI-1")]);
            sess.finish().unwrap();
            compositor.join().unwrap();
        }

        #[test]
        fn current_output_mode_flag_check_handles_known_and_unknown_bits() {
            assert!(is_current_output_mode(WEnum::Value(
                wl_output::Mode::Current
            )));
            assert!(is_current_output_mode(WEnum::Value(
                wl_output::Mode::Current | wl_output::Mode::Preferred
            )));
            assert!(!is_current_output_mode(WEnum::Value(
                wl_output::Mode::Preferred
            )));
            assert!(!is_current_output_mode(WEnum::Value(
                wl_output::Mode::empty()
            )));
            assert!(is_current_output_mode(WEnum::Unknown(0b101)));
            assert!(!is_current_output_mode(WEnum::Unknown(0b100)));
        }
    }

    use super::*;

    fn region(offset_x: f32) -> region_route::RegionRect {
        region_route::RegionRect {
            offset_x,
            offset_y: 0.0,
            width: 3840.0,
            height: 2160.0,
        }
    }

    #[test]
    fn absolute_point_on_second_monitor_routes_to_its_region() {
        let (l, r) = ([region(0.0)], [region(3840.0)]);
        let one = [("abs", &[l[0], r[0]][..])];
        assert_eq!(
            region_route::route_absolute(one, 6237.0, 1014.0).unwrap(),
            Some("abs")
        );
        let two = [("left", &l[..]), ("right", &r[..])];
        assert_eq!(
            region_route::route_absolute(two, 6237.0, 1014.0).unwrap(),
            Some("right")
        );
    }

    #[test]
    fn point_outside_announced_regions_is_an_error() {
        let both = [region(0.0), region(3840.0)];
        for x in [8000.0, 7680.0] {
            let err = region_route::route_absolute([("abs", &both[..])], x, 100.0).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("libei: ({x}, 100) lies outside every announced pointer region")
            );
        }
    }

    #[test]
    fn unmatched_point_cannot_escape_through_an_empty_candidate() {
        let l = [region(0.0)];
        let none: [region_route::RegionRect; 0] = [];
        let mixed = [("empty", &none[..]), ("left", &l[..])];
        let err = region_route::route_absolute(mixed, 6237.0, 1014.0).unwrap_err();
        assert_eq!(
            err.to_string(),
            "libei: (6237, 1014) lies outside every announced pointer region"
        );
    }

    #[test]
    fn a_negative_layout_point_is_refused_even_inside_a_region() {
        let wrapped = region_route::RegionRect {
            offset_x: -1920.0,
            offset_y: 0.0,
            width: 1920.0,
            height: 1080.0,
        };
        let regions = [wrapped];
        let err = region_route::route_absolute([("left", &regions[..])], -100.0, 10.0).unwrap_err();
        assert_eq!(
            err.to_string(),
            "libei: (-100, 10) is left of or above the layout origin, which libei cannot address"
        );
    }

    #[cfg(feature = "portal-input")]
    mod libei_adapters {
        use super::super::*;
        use libei::local_eis::{record, Emitted};

        fn motion(x: f32, y: f32) -> Emitted {
            Emitted::Motion("wide".into(), x, y)
        }

        #[test]
        fn click_adapter_does_not_clamp_or_shift_second_monitor_point() {
            let (result, events) =
                record(|| libei_click(crate::input::Request::default(), 6237, 1014, 1, 1));
            result.unwrap();
            assert_eq!(events[0], motion(6237.0, 1014.0));
            assert_eq!(events[1], motion(6237.0, 1014.0));
        }

        #[test]
        fn click_at_origin_means_output_centre_not_literal_origin() {
            let (result, events) = record(|| {
                libei_click_with(crate::input::Request::default(), 0, 0, 1, 1, || {
                    Ok((3840, 2160))
                })
            });
            result.unwrap();
            assert!(!events.contains(&motion(0.0, 0.0)));
            assert_eq!(events.first(), Some(&motion(1920.0, 1080.0)));
            let buttons: Vec<bool> = events
                .iter()
                .filter_map(|e| match e {
                    Emitted::Button(_, down) => Some(*down),
                    _ => None,
                })
                .collect();
            assert_eq!(buttons, vec![true, false]);
        }

        #[test]
        fn desktop_click_adapter_keeps_literal_origin() {
            let (result, events) =
                record(|| libei_click_point(crate::input::Request::default(), 0, 0, 1, 1));
            result.unwrap();
            assert_eq!(events[0], motion(0.0, 0.0));
            assert_eq!(events[1], motion(0.0, 0.0));
        }

        #[test]
        fn move_adapter_keeps_second_monitor_point_and_literal_origin() {
            let (result, events) =
                record(|| libei_move_absolute(crate::input::Request::default(), 6237, 1014));
            result.unwrap();
            assert_eq!(events, vec![motion(6237.0, 1014.0)]);
            let (result, events) =
                record(|| libei_move_absolute(crate::input::Request::default(), 0, 0));
            result.unwrap();
            assert_eq!(events, vec![motion(0.0, 0.0)]);
        }

        #[test]
        fn drag_adapter_keeps_endpoints_and_literal_origin() {
            let (result, events) = record(|| {
                libei_drag(
                    crate::input::Request::default(),
                    (0, 0),
                    (6237, 1014),
                    2,
                    0,
                    1,
                )
            });
            result.unwrap();
            assert_eq!(events.first(), Some(&motion(0.0, 0.0)));
            assert_eq!(events[events.len() - 2], motion(6237.0, 1014.0));
        }

        #[test]
        fn positioned_scroll_scrolls_after_a_valid_move() {
            let (result, events) = record(|| {
                libei_move_absolute(crate::input::Request::default(), 6237, 1014)?;
                libei_scroll(crate::input::Request::default(), "down", 1)
            });
            result.unwrap();
            assert_eq!(
                events,
                vec![motion(6237.0, 1014.0), Emitted::Scroll(0.0, 10.0)]
            );
        }

        #[test]
        fn positioned_scroll_to_an_invalid_point_emits_no_scroll() {
            let (result, events) = record(|| {
                libei_move_absolute(crate::input::Request::default(), 8000, 100)?;
                libei_scroll(crate::input::Request::default(), "down", 1)
            });
            assert_eq!(
                result.unwrap_err().to_string(),
                "libei: (8000, 100) lies outside every announced pointer region"
            );
            assert_eq!(events, vec![]);
        }
    }

    #[test]
    fn no_announced_regions_falls_back() {
        let none: [region_route::RegionRect; 0] = [];
        assert_eq!(
            region_route::route_absolute([("abs", &none[..])], 6237.0, 1.0).unwrap(),
            None
        );
    }

    #[test]
    fn punctuation_shortcuts_preserve_modifiers_without_implicit_shift() {
        for (keys, expected_mods, physical_key) in [
            (vec!["Ctrl", ","], vec!["ctrl"], evdev::Key::KEY_COMMA),
            (vec!["Ctrl", "Comma"], vec!["ctrl"], evdev::Key::KEY_COMMA),
            (vec!["Ctrl", "/"], vec!["ctrl"], evdev::Key::KEY_SLASH),
            (
                vec!["Ctrl", "Shift", "/"],
                vec!["ctrl", "shift"],
                evdev::Key::KEY_SLASH,
            ),
        ] {
            let keys = keys.into_iter().map(String::from).collect::<Vec<_>>();
            let (mods, key) = partition_modifiers(&keys).unwrap();
            assert_eq!(mods, expected_mods);
            assert_eq!(key_to_evdev(&key), Some(u32::from(physical_key.code())));
        }

        for shifted in ["?", ":", "+"] {
            assert_eq!(key_to_evdev(shifted), None);
        }
    }

    #[cfg(feature = "portal-input")]
    #[test]
    fn libei_hotkey_deduplicates_modifiers_and_excludes_final_keycode() {
        use super::libei::KeyTransition::{Press, Release};

        let keys: Vec<String> = ["ctrl", "control", "c"]
            .into_iter()
            .map(String::from)
            .collect();
        let (mods, key) = partition_modifiers(&keys).unwrap();
        let (transitions, presses) = super::libei_hotkey_transitions(&mods, &key).unwrap();
        assert_eq!(
            transitions,
            vec![Press(29), Press(46), Release(46), Release(29)]
        );
        assert_eq!(presses, 2);

        let ordered_keys: Vec<String> = [
            "ctrl", "shift", "control", "alt", "shift", "super", "meta", "c",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let (mods, key) = partition_modifiers(&ordered_keys).unwrap();
        let (transitions, presses) = super::libei_hotkey_transitions(&mods, &key).unwrap();
        assert_eq!(
            transitions,
            vec![
                Press(29),
                Press(42),
                Press(56),
                Press(125),
                Press(46),
                Release(46),
                Release(125),
                Release(56),
                Release(42),
                Release(29),
            ]
        );
        assert_eq!(presses, 5);

        let dup_final_mods: Vec<String> = ["ctrl", "shift", "ctrl"]
            .into_iter()
            .map(String::from)
            .collect();
        let (transitions, presses) =
            super::libei_hotkey_transitions(&dup_final_mods, "ctrl").unwrap();
        assert_eq!(
            transitions,
            vec![Press(42), Press(29), Release(29), Release(42)]
        );
        assert_eq!(presses, 2);

        assert!(super::libei_hotkey_transitions(&["unknown".into()], "c").is_err());
    }

    fn window(xid: u64, pid: Option<u32>, title: &str) -> WindowInfo {
        WindowInfo {
            xid,
            pid,
            app_name: String::new(),
            title: title.to_owned(),
            is_on_screen: true,
            z_index: None,
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        }
    }

    #[test]
    fn atspi_merge_keeps_x11_geometry_owner_and_native_only_frames() {
        let mut windows = vec![window(10, Some(100), "XWayland")];
        let x11_pids = std::collections::HashSet::from([100]);
        merge_atspi_windows(
            &mut windows,
            &x11_pids,
            vec![
                window(100 << 16, Some(100), "XWayland duplicate"),
                window(200 << 16, Some(200), "Native Wayland"),
                window(1, None, "Unknown native frame"),
            ],
        );
        assert_eq!(windows.len(), 3);
        assert_eq!(windows[0].xid, 10);
        assert_eq!(windows[1].pid, Some(200));
        assert_eq!(windows[2].pid, None);
    }

    #[test]
    fn pid_filter_excludes_other_process_windows() {
        let filtered = apply_pid_filter(
            vec![
                window(10, Some(100), "wanted"),
                window(20, Some(200), "other"),
                window(30, None, "unknown"),
            ],
            Some(100),
        );
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].pid, Some(100));
        assert_eq!(filtered[0].xid, 10);
    }

    #[test]
    fn zero_geometry_does_not_replace_a_real_observed_origin() {
        let pid = u32::MAX - 17;
        let mut observed = window(0x100_0001, Some(pid), "Observed");
        observed.x = 120;
        observed.y = 80;
        let mut ids = identity::Windows::default();
        ids.list(observed.xid, Some((pid, 1)));
        ids.remember_origins(&[observed]);
        assert_eq!(ids.origin((pid, 1)), Some((120, 80)));

        ids.remember_origins(&[window(0x100_0001, Some(pid), "Unknown")]);
        assert_eq!(ids.origin((pid, 2)), None);
        assert_eq!(ids.origin((pid, 1)), Some((120, 80)));
    }

    #[test]
    fn a_kwin_popup_does_not_replace_its_window_s_observed_origin() {
        let pid = u32::MAX - 18;
        let mut parent = window(0x100_0002, Some(pid), "Parent");
        (parent.x, parent.y) = (120, 80);
        let popup = kwin_capture::register_popup("origin-popup", "main");
        let mut popup = window(popup, Some(pid), "Popup of Parent");
        (popup.x, popup.y) = (300, 200);
        let mut ids = ids();
        ids.list(parent.xid, Some((pid, 1)));
        ids.list(popup.xid, Some((pid, 1)));
        ids.remember_origins(&[parent, popup]);
        assert_eq!(ids.origin((pid, 1)), Some((120, 80)));
    }

    #[test]
    fn native_enrichment_matches_plain_atspi_title() {
        let mut native = window(42, None, "CUA Fixture [cua-fixture]");
        native.app_name = "cua-fixture".into();
        let mut accessible = window(123 << 16, Some(123), "CUA Fixture");
        accessible.x = 20;
        accessible.y = 30;
        accessible.width = 800;
        accessible.height = 600;

        let enriched = enrich_native_windows(vec![native], &[accessible], false);

        assert_eq!(enriched[0].xid, 42);
        assert_eq!(enriched[0].pid, Some(123));
        assert_eq!((enriched[0].x, enriched[0].y), (20, 30));
        assert_eq!((enriched[0].width, enriched[0].height), (800, 600));
    }

    #[test]
    fn unmatched_ext_windows_do_not_satisfy_pid_filter() {
        let windows = vec![window(0xF000_0000, None, "Protocol-only")];
        assert!(native_windows_for_pid(windows, 4242).is_none());
    }

    #[test]
    fn native_title_match_recovers_pid_without_replacing_native_id() {
        let native = vec![window(77, None, "CuaTestHarness")];
        let mut accessible = window(123 << 16, Some(123), "CuaTestHarness");
        accessible.x = 20;
        accessible.y = 30;
        accessible.width = 800;
        accessible.height = 600;
        let enriched = enrich_native_windows(native, &[accessible], false);
        assert_eq!(enriched[0].xid, 77);
        assert_eq!(enriched[0].pid, Some(123));
        assert_eq!(
            (
                enriched[0].x,
                enriched[0].y,
                enriched[0].width,
                enriched[0].height
            ),
            (20, 30, 800, 600)
        );
    }

    #[test]
    fn nested_enrichment_adopts_stable_atspi_id() {
        let native = vec![window(77, None, "CuaTestHarness")];
        let accessible = window(123 << 16, Some(123), "CuaTestHarness");
        let enriched = enrich_native_windows(native, &[accessible], true);
        assert_eq!(enriched[0].xid, 123 << 16);
        assert_eq!(enriched[0].pid, Some(123));
        assert_eq!(
            identity_for(enriched[0].xid).unwrap().title,
            "CuaTestHarness"
        );
    }

    #[test]
    fn inject_target_correlates_native_identity_to_unique_atspi_pid() {
        let identity = ToplevelIdentity {
            title: "Unique sentinel".into(),
            app_id: "electron".into(),
        };
        let windows = vec![
            window(10, Some(100), "Background fixture"),
            window(20, Some(200), "Unique sentinel"),
        ];
        assert_eq!(
            unique_atspi_pid_for_identity(&identity, &windows),
            Some(200)
        );
    }

    #[test]
    fn inject_target_prefers_explicit_positive_pid() {
        assert_eq!(inject_app(123).unwrap(), "root:123");
        assert!(inject_app(0).is_err());
    }

    #[test]
    fn inject_target_refuses_ambiguous_title_pid_correlation() {
        let identity = ToplevelIdentity {
            title: "Shared title".into(),
            app_id: "electron".into(),
        };
        let windows = vec![
            window(10, Some(100), "Shared title"),
            window(20, Some(200), "Shared title"),
        ];
        assert_eq!(unique_atspi_pid_for_identity(&identity, &windows), None);
    }

    #[test]
    fn unproven_wayland_geometry_fails_closed_before_capture() {
        let display_called = std::cell::Cell::new(false);
        let error = crop_attested_window(
            0x2962,
            |xid| {
                Err(surface_identity_unproven(
                    xid,
                    "fixture surface is off-workspace",
                ))
            },
            || {
                display_called.set(true);
                Ok(CapturedImage::Png(vec![9, 9, 9]))
            },
        )
        .expect_err("Wayland output pixels cannot prove a window surface");

        assert!(is_surface_identity_unproven(&error));
        assert!(error.to_string().contains("window 10594"));
        assert!(!display_called.get());
    }

    #[test]
    fn gnome_window_capture_refuses_helpers_below_api_9() {
        for (api, loaded) in [
            (Some(8), "the loaded GNOME helper is API 8;"),
            (
                None,
                "the loaded GNOME helper did not report its API version;",
            ),
        ] {
            let error =
                gnome_window_capture(0x2962, shell_helper::WindowCapture::HelperTooOld { api })
                    .expect("an older helper must not fall through to another route")
                    .expect_err("an older helper has no per-window capture");
            assert!(is_surface_identity_unproven(&error));
            let message = error.to_string();
            assert!(message.contains(loaded), "{message}");
            assert!(message.contains("needs API 9 or newer"), "{message}");
            assert!(
                message.contains("Re-run the Cua Driver installer, then log out and back in"),
                "{message}"
            );
        }
        let refused = gnome_window_capture(0x2962, shell_helper::WindowCapture::Unavailable)
            .expect("a refused capture must not fall through to another route")
            .expect_err("a refused capture has no image");
        assert!(is_surface_identity_unproven(&refused));
        assert_eq!(
            gnome_window_capture(0x2962, shell_helper::WindowCapture::Png(vec![1]))
                .map(Result::unwrap),
            Some(vec![1])
        );
        assert!(gnome_window_capture(0x2962, shell_helper::WindowCapture::NoHelper).is_none());
    }

    #[test]
    fn listed_wayland_identity_remains_valid_when_current_enumeration_hides_it() {
        let pid = std::process::id();
        let window_id = 0x000f_2962_0001;
        assert!(!window_was_listed_for_pid(pid, window_id));

        remember_listed_windows(
            &[WindowInfo {
                xid: window_id,
                pid: Some(pid),
                app_name: String::new(),
                title: String::new(),
                is_on_screen: false,
                z_index: None,
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            }],
            None,
        );

        assert!(window_was_listed_for_pid(pid, window_id));
        assert!(!window_was_listed_for_pid(pid + 1, window_id));
        assert!(!window_was_listed_for_pid(pid, window_id + 1));
    }

    #[test]
    fn remember_listed_windows_replaces_stale_owner_and_verifies_live_pid() {
        use crate::wlr_foreign_toplevel::PidOwnership;
        let pid = std::process::id();
        let window_id = 0x000f_6711_0001_u64;
        let prior_pid = u32::MAX - 1;
        ids().list(window_id, Some((prior_pid, 42)));
        remember_listed_windows(
            &[WindowInfo {
                xid: window_id,
                pid: Some(pid),
                app_name: "chromium".into(),
                title: "New Tab [chromium]".into(),
                is_on_screen: true,
                z_index: None,
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            }],
            None,
        );
        assert!(window_was_listed_for_pid(pid, window_id));
        assert_eq!(ids().owner(window_id).unwrap().0, pid);
        assert_eq!(listed_pid_ownership(pid, window_id), PidOwnership::Verified);
        assert_eq!(
            listed_pid_ownership(u32::MAX, window_id),
            PidOwnership::Mismatch {
                owner_pid: Some(pid),
            }
        );

        // When a later listing reports pid=None for the same window, evict it.
        remember_listed_windows(
            &[WindowInfo {
                xid: window_id,
                pid: None,
                app_name: "chromium".into(),
                title: "New Tab [chromium]".into(),
                is_on_screen: true,
                z_index: None,
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            }],
            None,
        );
        assert!(!window_was_listed_for_pid(pid, window_id));
        assert_eq!(listed_pid_ownership(pid, window_id), PidOwnership::Unknown);
    }

    #[test]
    fn refresh_wlr_registry_preserves_conflicting_cached_identity() {
        let protocol_id = 0xff00_6711_u32;
        let window_id = u64::from(protocol_id);
        let pid = std::process::id();
        remember_identity(
            window_id,
            &Toplevel {
                title: "New Tab".into(),
                app_id: "chromium".into(),
                closed: false,
                activated: false,
            },
        );
        let mut state = State::default();
        state.toplevels.insert(
            protocol_id,
            Toplevel {
                title: "bash".into(),
                app_id: "foot".into(),
                closed: false,
                activated: true,
            },
        );
        let atspi = [WindowInfo {
            xid: 0x000f_6711_0002,
            pid: Some(pid),
            app_name: "foot".into(),
            title: "bash".into(),
            is_on_screen: true,
            z_index: None,
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        }];
        refresh_wlr_registry(&state, window_id, &atspi);
        let identity = cached_wlr_identity(window_id).expect("cached identity preserved");
        assert_eq!(identity.title, "New Tab");
        assert_eq!(identity.app_id, "chromium");
        assert!(!window_was_listed_for_pid(pid, window_id));
    }

    #[test]
    fn compositor_attested_visible_wayland_surface_keeps_window_capture() {
        let source = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            8,
            6,
            image::Rgba([20, 40, 60, 255]),
        ));
        let mut encoded = std::io::Cursor::new(Vec::new());
        source
            .write_to(&mut encoded, image::ImageFormat::Png)
            .expect("encode fixture PNG");
        let cropped = crop_attested_window(
            42,
            |_| {
                Ok(WaylandWindowCrop {
                    x: 2,
                    y: 1,
                    width: 3,
                    height: 4,
                })
            },
            || Ok(CapturedImage::Png(encoded.into_inner())),
        )
        .expect("visible compositor-attested Wayland surface should capture");
        assert_eq!((cropped.width, cropped.height), (3, 4));
        assert_eq!(cropped.rgba, [20, 40, 60, 255].repeat(12));
    }

    #[test]
    fn ext_toplevel_window_capture_returns_the_toplevel_copy_without_a_crop() {
        let frame = RgbaFrame {
            width: 1,
            height: 1,
            rgba: vec![7; 4],
        };
        let Outcome::Done(bytes) = ext_toplevel_window(0xF000_0000, Some(Ok(frame.clone()))) else {
            panic!("an ext-listed window should capture through its toplevel source");
        };
        assert_eq!(bytes, frame);
        assert!(
            matches!(ext_toplevel_window(0x2962, None), Outcome::NotApplicable),
            "a window not listed through ext-foreign-toplevel-list takes the next route"
        );
    }

    #[test]
    fn refused_ext_toplevel_copy_fails_closed_naming_the_cause() {
        let Outcome::Refused(error) = ext_toplevel_window(
            0xF000_0000,
            Some(Err(anyhow::anyhow!(
                "compositor does not expose \
                 ext_foreign_toplevel_image_capture_source_manager_v1"
            ))),
        ) else {
            panic!("a refused toplevel copy must not fall back to a crop");
        };

        assert!(is_surface_identity_unproven(&error));
        assert_eq!(
            error.to_string(),
            "surface_identity_unproven: Wayland capture cannot prove pixels belong to window \
             4026531840: ext toplevel capture: compositor does not expose \
             ext_foreign_toplevel_image_capture_source_manager_v1"
        );
    }

    #[test]
    fn ext_toplevel_capture_refuses_unproven_and_mismatched_pid() {
        let id = ext_toplevel::test_register_identifier("opaque-9668-ownership");
        let self_pid = std::process::id();

        // Unattributed toplevel: requesting capture with any explicit PID fails closed.
        let Outcome::Refused(unknown) =
            ext_toplevel_window(id, ext_toplevel_capture(id, Some(self_pid)))
        else {
            panic!("unattributed ext toplevel capture must fail closed");
        };
        assert!(is_surface_identity_unproven(&unknown), "{unknown}");
        assert!(unknown.to_string().contains("cannot verify"), "{unknown}");

        // Record self_pid as the live owner; a different PID must still be refused.
        remember_listed_windows(
            &[WindowInfo {
                xid: id,
                pid: Some(self_pid),
                app_name: "com.system76.CosmicTerm".into(),
                title: "Terminal".into(),
                is_on_screen: true,
                z_index: None,
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            }],
            None,
        );
        let Outcome::Refused(wrong) =
            ext_toplevel_window(id, ext_toplevel_capture(id, Some(u32::MAX - 3)))
        else {
            panic!("mismatched PID ext toplevel capture must fail closed");
        };
        assert!(is_surface_identity_unproven(&wrong), "{wrong}");
        assert!(wrong.to_string().contains("belongs to pid"), "{wrong}");
    }

    #[test]
    fn foreign_toplevel_state_requires_activated_value() {
        let states = [0_u32, 2_u32, 3_u32]
            .into_iter()
            .flat_map(u32::to_ne_bytes)
            .collect::<Vec<_>>();
        assert!(foreign_toplevel_state_is_activated(&states));

        let inactive = [0_u32, 1_u32, 3_u32]
            .into_iter()
            .flat_map(u32::to_ne_bytes)
            .collect::<Vec<_>>();
        assert!(!foreign_toplevel_state_is_activated(&inactive));
    }

    #[test]
    fn foreign_toplevel_state_ignores_incomplete_wire_values() {
        assert!(!foreign_toplevel_state_is_activated(&[2, 0, 0]));
    }

    #[test]
    fn shell_helper_capture_failure_is_terminal() {
        let result = checked_shell_helper_capture(true, || None)
            .expect("available helper must produce a terminal result");
        assert_eq!(
            result.unwrap_err().to_string(),
            "GNOME compositor helper capture failed"
        );
    }

    #[test]
    fn kwin_desktop_capture_runs_only_on_kwin_with_the_switch_on() {
        let unasked = || -> bool { panic!("the switch is not read") };
        let uncaptured = || -> anyhow::Result<Vec<u8>> { panic!("KWin is not asked") };
        assert_eq!(kwin_workspace_capture(false, unasked, uncaptured), None);
        // Off, or on with a saved portal Deny: the portal tier decides.
        assert_eq!(kwin_workspace_capture(true, || false, uncaptured), None);
        let shot = || Ok(b"kwin".to_vec());
        assert_eq!(
            kwin_workspace_capture(true, || true, shot),
            Some(b"kwin".to_vec())
        );
        // A KWin that refuses leaves the rest of the cascade to run.
        let refused = || -> anyhow::Result<Vec<u8>> { anyhow::bail!("not authorized") };
        assert_eq!(kwin_workspace_capture(true, || true, refused), None);
    }

    #[test]
    fn unavailable_shell_helper_does_not_attempt_capture() {
        let called = std::cell::Cell::new(false);
        let result = checked_shell_helper_capture(false, || {
            called.set(true);
            Some(vec![1, 2, 3])
        });
        assert!(result.is_none());
        assert!(!called.get());
    }

    /// Run the display routes' portal-then-X11 tail with a portal request
    /// that resolves to `outcome`, reporting whether X11 was captured. The
    /// refusal contract is owned by `tests/portal_screenshot_cascade.rs`,
    /// which drives the public capture path against a portal on D-Bus.
    fn portal_tail(
        outcome: Result<String, portal_screenshot::RequestError>,
    ) -> (anyhow::Result<Vec<u8>>, bool) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let x11_called = std::cell::Cell::new(false);
        let mut outcome = Some(outcome);
        let result = crate::routes::first_route(
            "display capture",
            &[Backend::Portal, Backend::X11],
            |route| match route {
                Backend::Portal => Outcome::optional({
                    rt.block_on(portal_screenshot::request_outcome(
                        async { outcome.take().expect("one portal request") },
                        portal_screenshot::SCREENSHOT_TIMEOUT,
                    ))
                }),
                Backend::X11 => {
                    x11_called.set(true);
                    Outcome::Done(b"x11-root".to_vec())
                }
                other => panic!("{other:?} is not in the tail"),
            },
        );
        (result, x11_called.get())
    }

    #[test]
    fn portal_unavailable_falls_through_to_x11() {
        for unavailable in [
            ashpd::Error::NoResponse.into(),
            portal_screenshot::RequestError::Connect(anyhow::anyhow!("session bus unreachable")),
        ] {
            let (result, x11_called) = portal_tail(Err(unavailable));
            assert_eq!(result.unwrap(), b"x11-root");
            assert!(x11_called);
        }
    }

    #[test]
    fn injectable_text_accepts_printable_ascii_newline_and_tab() {
        validate_injectable_text("Hello, World! 123 @#$%\t\n").expect("printable ASCII is typable");
        // The full printable ASCII span the compositor chartab covers.
        let printable: String = (0x20u8..=0x7e).map(|b| b as char).collect();
        validate_injectable_text(&printable).expect("every printable ASCII byte is typable");
    }

    #[test]
    fn injectable_text_rejects_unicode_and_other_controls() {
        for bad in [
            "café",
            "emoji 😀",
            "bell\u{07}",
            "null\u{00}",
            "delete\u{7f}",
            "cr\r",
        ] {
            assert!(
                validate_injectable_text(bad).is_err(),
                "{bad:?} must be rejected before it reaches the compositor"
            );
        }
    }

    #[test]
    fn injectable_key_accepts_whitelist_case_insensitively() {
        for good in [
            "enter", "Enter", "RETURN", "tab", "Escape", "esc", "space", "up", "Left", "f1", "F12",
        ] {
            validate_injectable_key(good).unwrap_or_else(|e| panic!("{good:?} should pass: {e}"));
        }
    }

    #[test]
    fn injectable_key_rejects_unsupported_names() {
        for bad in ["f13", "ctrl", "a", "delete", "home", "pageup", ""] {
            assert!(
                validate_injectable_key(bad).is_err(),
                "{bad:?} is not in the compositor whitelist"
            );
        }
    }

    #[test]
    fn injectable_hotkey_normalizes_supported_chords() {
        let keys = vec!["control".to_owned(), "SHIFT".to_owned(), "7".to_owned()];
        assert_eq!(
            validate_injectable_hotkey(&keys).expect("supported chord"),
            ("ctrl,shift".to_owned(), "7".to_owned())
        );
        assert!(validate_injectable_hotkey(&["7".to_owned()]).is_err());
        assert!(validate_injectable_hotkey(&["hyper".to_owned(), "k".to_owned()]).is_err());
    }

    #[test]
    fn standalone_modifiers_map_to_native_keyboard_keys() {
        for (aliases, keysym, evdev) in [
            (&["ctrl", "control"][..], "Control_L", 29),
            (&["alt"][..], "Alt_L", 56),
            (&["shift"][..], "Shift_L", 42),
            (
                &["super", "meta", "cmd", "command", "win", "windows"][..],
                "Super_L",
                125,
            ),
        ] {
            for alias in aliases {
                for key in [alias.to_string(), alias.to_uppercase()] {
                    assert_eq!(key_to_keysym(&key), keysym, "wtype key {key}");
                    assert_eq!(key_to_evdev(&key), Some(evdev), "libei key {key}");
                }
            }
        }
        assert_eq!(key_to_keysym("Super_R"), "Super_R");
    }

    #[test]
    #[ignore = "requires a focused native Wayland surface and wtype"]
    fn standalone_modifiers_reach_wayland_keyboard() {
        for key in ["meta", "ctrl", "alt", "shift"] {
            press_key_focused(crate::input::Request::default(), key)
                .unwrap_or_else(|error| panic!("{key}: {error}"));
            press_key_focused(crate::input::Request::default(), "escape")
                .expect("input remains usable after a modifier tap");
        }
    }

    #[test]
    fn wtype_hotkey_keeps_primer_chord_and_releases_in_order() {
        let args = wtype_hotkey_args(&["ctrl".into(), "shift".into()], "7");
        assert_eq!(
            args,
            [
                "-k", "Shift_L", "-s", "30", "-M", "ctrl", "-M", "shift", "-s", "20", "-k", "7",
                "-s", "20", "-m", "shift", "-m", "ctrl",
            ]
        );
    }

    #[test]
    fn compositor_geometry_replaces_the_shadowed_accessibility_frame() {
        // GTK3's accessible frame on cua-compositor counts its 26x23 px
        // client-side shadow; the compositor places and captures 560x757.
        let mut window = WindowInfo {
            xid: 1,
            pid: Some(7),
            app_name: "main.py".into(),
            title: "CuaTestHarness GTK3".into(),
            is_on_screen: true,
            z_index: None,
            x: 0,
            y: 0,
            width: 612,
            height: 809,
        };
        let reply = parse_inject_geometry("geometry -26 -23 0 0 560 757").unwrap();
        apply_inject_geometry(&mut window, reply);
        assert_eq!(
            (window.x, window.y, window.width, window.height),
            (0, 0, 560, 757)
        );

        let older = parse_inject_geometry("geometry -26 -23 40 50").unwrap();
        apply_inject_geometry(&mut window, older);
        assert_eq!(
            (window.x, window.y, window.width, window.height),
            (40, 50, 560, 757)
        );
    }

    #[test]
    fn desktop_drag_sends_press_motions_and_release_at_the_endpoints() {
        assert_eq!(
            inject_drag_desktop_lines((10, 20), (50, -20), 4, 272),
            vec![
                "n 10 20",
                "p 10 20 272 1",
                "n 20 10",
                "n 30 0",
                "n 40 -10",
                "n 50 -20",
                "p 50 -20 272 0",
            ]
        );
        // Zero steps still reaches the endpoint before the release.
        assert_eq!(
            inject_drag_desktop_lines((1, 2), (3, 4), 0, 273),
            vec!["n 1 2", "p 1 2 273 1", "n 3 4", "p 3 4 273 0"]
        );
    }

    #[test]
    fn desktop_scroll_sends_one_compositor_hit_tested_wheel_line_per_tick() {
        assert_eq!(
            inject_scroll_desktop_lines(118, 740, "down", 3).unwrap(),
            vec!["e 118 740 0 15.0"; 3]
        );
        assert_eq!(
            inject_scroll_desktop_lines(5, 6, "LEFT", 0).unwrap(),
            vec!["e 5 6 1 -15.0"]
        );
        assert_eq!(
            inject_scroll_desktop_lines(5, 6, "up", 1).unwrap(),
            vec!["e 5 6 0 -15.0"]
        );
        assert_eq!(
            inject_scroll_desktop_lines(5, 6, "diagonal", 1)
                .unwrap_err()
                .to_string(),
            "unsupported cua-compositor scroll direction \"diagonal\""
        );
    }

    #[test]
    fn abandoned_drag_releases_only_the_pressed_buttons_on_a_clean_socket() {
        use std::io::{BufReader, Write};
        use std::os::unix::net::UnixListener;
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("input");
        let listener = UnixListener::bind(&path).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let mut lines = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                parse_inject_hello(&read_inject_line(&mut reader).unwrap()).unwrap();
                writeln!(stream, "{INJECT_PROTO_HELLO}").unwrap();
                while let Ok(line) = read_inject_line(&mut reader) {
                    lines.push(line.trim().to_owned());
                    writeln!(stream, "ok").unwrap();
                }
            }
            tx.send(lines).unwrap();
        });
        let action = crate::input::action::Action::new(Duration::from_secs(5));
        let socket =
            InjectSocket::connect(Request::new(&action), path.to_string_lossy().into_owned())
                .unwrap();
        let result = socket.gesture(|s| {
            s.press("b pid:3 0 272 1", "b pid:3 0 272 0".to_owned())?;
            action.abandon();
            s.press("b pid:7 1 272 1", "b pid:7 1 272 0".to_owned())
        });
        assert!(result.is_err());
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            ["b pid:3 0 272 1", "b pid:3 0 272 0"]
        );
        server.join().unwrap();
    }

    #[test]
    fn hello_reply_parses_exact_banner_and_rejects_mismatch() {
        parse_inject_hello("cua-inject v1\n").expect("verbatim banner is accepted");
        parse_inject_hello("  cua-inject v1  ").expect("surrounding whitespace is tolerated");
        assert!(parse_inject_hello("cua-inject v2").is_err());
        assert!(parse_inject_hello("err unsupported-version").is_err());
        assert!(parse_inject_hello("garbage").is_err());
    }

    #[test]
    fn command_reply_parses_ok_and_surfaces_error_reason() {
        parse_inject_reply("ok\n").expect("ok is success");
        parse_inject_reply("ok").expect("ok without newline is success");
        let err = parse_inject_reply("err ambiguous-app-id\n").unwrap_err();
        assert!(err.to_string().contains("ambiguous-app-id"));
        assert!(parse_inject_reply("err").is_err());
        assert!(parse_inject_reply("maybe").is_err());
    }

    #[test]
    fn geometry_reply_is_strict_and_signed() {
        assert_eq!(
            parse_inject_geometry("geometry -4 23 10 20\n").unwrap(),
            InjectGeometry {
                accessibility_offset: (-4, 23),
                origin: (10, 20),
                size: None,
            }
        );
        assert_eq!(
            parse_inject_geometry("geometry -26 -23 0 0 560 757").unwrap(),
            InjectGeometry {
                accessibility_offset: (-26, -23),
                origin: (0, 0),
                size: Some((560, 757)),
            }
        );
        assert!(parse_inject_geometry("geometry 1").is_err());
        assert!(parse_inject_geometry("geometry -26 -23 0 0 560").is_err());
        assert!(parse_inject_geometry("geometry -26 -23 0 0 0 757").is_err());
        assert!(parse_inject_geometry("geometry -26 -23 0 0 -560 757").is_err());
        assert!(parse_inject_geometry("err target-not-found").is_err());
        assert!(parse_inject_geometry("ok").is_err());
    }
}
