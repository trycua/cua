// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Client for the bundled **cua WinRects** GNOME Shell extension
//! (`org.cua.WinRects`, see `wayland-helper/winrects@cua/`).
//!
//! On GNOME Mutter (and other non-wlroots compositors) a normal client cannot
//! query a window's on-screen origin (`org.gnome.Shell.Introspect.GetWindows`
//! is privacy-denied; Wayland exposes no global coordinates) nor position an
//! overlay surface at a screen coordinate (no `zwlr_layer_shell_v1`). Both are
//! solvable only from *inside* the compositor — which is what the extension is
//! for. It runs in the shell's privileged context and exposes:
//!
//! - `GetRects() -> json` — every window's `meta_window.get_frame_rect()` (screen
//!   geometry), so `screen_xy = window_origin + AT-SPI CoordType::Window xy`
//!   (the GNOME analogue of the X11 `_GTK_FRAME_EXTENTS` reconstruction).
//! - `MoveCursor(x,y)` / `ClickPulse(x,y)` / `HideCursor()` — draw the agent
//!   cursor as a Clutter actor on the compositor stage.
//! - `SetCursorColor(...)` / `SetSessionLabel(...)` — show which session it is.
//! - `PlayCursorPath(json)` / `SetCursorLook(json)` (API 11) — play one glide
//!   and turn the helper's own resting motion off (`shell_cursor`).
//! - `CaptureWindow(id,pid)` (API 9) / `CaptureWindowPreview(id,pid,max)`
//!   (API 10) — snapshot one window's own actor, so a covering window never
//!   shows; the preview variant downscales on the GPU first.
//! - `MoveResize(id,pid,x,y,width,height)` (API 15) — atomically verify the
//!   owner PID and move/resize a top-level window frame in stage pixels.
//!
//! Everything here is **best-effort**: if the extension isn't installed/enabled
//! the calls return `None` / no-op and callers keep the prior behaviour (no
//! screen coords, no Wayland cursor). Reuses one session-bus connection on a
//! dedicated runtime; preview frames do not spawn subprocesses or poll for exit.

use std::os::unix::fs::MetadataExt;
mod adapter;
mod transport;
pub(super) use adapter::Adapter;
use std::time::{Duration, Instant};

use super::compositor_peer::{current_uid, parse_first_u32, parse_quoted_string};
#[cfg(feature = "portal-input")]
use super::kwin_keystate::LockKeys;
use crate::foreign_toplevel_pid::sole;
use crate::x11::WindowInfo;
use cua_driver_core::desktop_state::foreground::operation_deadline;
use cua_driver_core::image_utils::RgbaFrame;
use cua_driver_core::os::RawCapture;

const FOCUS_CONFIRM: Duration = Duration::from_millis(500);
const CALL_CAP: Duration = Duration::from_millis(800);
const CAPTURE_CAP: Duration = Duration::from_secs(5);

const DEST: &str = "org.cua.WinRects";
const COMPOSITOR_DEST: &str = "org.gnome.Shell";
const PATH: &str = "/org/cua/WinRects";
const IFACE: &str = "org.cua.WinRects";
const DBUS_DEST: &str = "org.freedesktop.DBus";
const DBUS_PATH: &str = "/org/freedesktop/DBus";
const DBUS_IFACE: &str = "org.freedesktop.DBus";
const BROWSER_HELPER_API_VERSION: u32 = 4;
const SEMANTIC_CURSOR_API_VERSION: u32 = 8;
/// `CaptureWindow(id, pid)`: per-window actor capture.
pub const WINDOW_CAPTURE_API_VERSION: u32 = 9;
/// `CaptureWindowPreview(id, pid, max_dimension)`: GPU-downscaled capture.
pub const WINDOW_PREVIEW_API_VERSION: u32 = 10;
/// `SetCursorLook(json)` / `PlayCursorPath(json)`: the helper plays the glide
/// as timed positions.
pub const POSE_CURSOR_API_VERSION: u32 = 11;
/// `GetKeyboard()`: the active layout, the lock keys and held modifiers.
pub const KEYBOARD_API_VERSION: u32 = 14;
/// `MoveResize(id, pid, x, y, width, height)`: structured top-level frame geometry mutation.
pub const MOVE_RESIZE_API_VERSION: u32 = 15;

#[derive(Debug, Clone)]
struct ShellWindow {
    info: WindowInfo,
    focused: bool,
    /// An open menu, combo list or tooltip. Helpers before API 14 don't say.
    popup: bool,
    /// Where the client's surface starts. `None` from a Shell without it.
    surface: Option<(i32, i32)>,
}

/// Where Mutter puts one window: the frame it manages, and where the client's
/// surface starts, outside that frame when the client draws its own shadow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Placement {
    pub(crate) frame: (i32, i32, u32, u32),
    pub(crate) surface: (i32, i32),
}

pub fn available() -> bool {
    shell_owner(false, operation_deadline(CALL_CAP)).is_some()
}

/// Whether GNOME Shell is this session's compositor: the desktop name says
/// so, or `org.gnome.Shell` has an owner on the session bus. The bus check
/// keeps a daemon started without `XDG_CURRENT_DESKTOP` from treating GNOME
/// as a compositor with no Shell at all.
pub fn gnome_shell_session() -> bool {
    super::compositor_peer::declares_desktop("gnome") || shell_owned(operation_deadline(CALL_CAP))
}

/// Whether `org.gnome.Shell` has an owner on the session bus. Not capped by
/// the current action: [`crate::desktop`] keeps the answer for the life of
/// the process, so an action short of time must not decide it.
pub(crate) fn shell_on_bus() -> bool {
    shell_owned(Instant::now() + CALL_CAP)
}

fn shell_owned(deadline: Instant) -> bool {
    SessionShellProbe {
        deadline,
        recheck_after_version_timeout: false,
    }
    .name_owner(COMPOSITOR_DEST)
    .is_some()
}

/// Whether the helper plays pose tracks ([`POSE_CURSOR_API_VERSION`]).
pub fn pose_cursor_available() -> bool {
    shell_owner_with_min_version(Some(POSE_CURSOR_API_VERSION), operation_deadline(CALL_CAP))
        .is_some()
}

pub fn semantic_cursor_available() -> bool {
    shell_owner_with_min_version(
        Some(SEMANTIC_CURSOR_API_VERSION),
        operation_deadline(CALL_CAP),
    )
    .is_some()
}

/// Call `method` on the verified helper; the owner checks and the call
/// share one `deadline`.
fn gdbus_call(method: &str, args: &[String], deadline: Instant) -> Option<String> {
    let owner = shell_owner(false, deadline)?;
    transport::call(&owner, PATH, &format!("{IFACE}.{method}"), args, deadline)
}

fn trusted_gdbus_call(method: &str, args: &[String], deadline: Instant) -> Option<String> {
    let owner = shell_owner(true, deadline)?;
    transport::call(&owner, PATH, &format!("{IFACE}.{method}"), args, deadline)
}

/// Resolve the helper's immutable unique bus name and prove that it is hosted
/// by this user's system-installed GNOME Shell process. Browser-sensitive
/// callers additionally require the current helper API. Calling the unique
/// name closes the race where another process replaces the well-known name
/// after ownership is checked.
fn shell_owner(require_browser_api: bool, deadline: Instant) -> Option<String> {
    shell_owner_with_min_version(
        require_browser_api.then_some(BROWSER_HELPER_API_VERSION),
        deadline,
    )
}

fn shell_owner_with_min_version(min_version: Option<u32>, deadline: Instant) -> Option<String> {
    let probe = SessionShellProbe {
        deadline,
        recheck_after_version_timeout: false,
    };
    select_shell_owner(&probe, min_version)
}

/// Session-bus and procfs observations behind [`select_shell_owner`]. The
/// selection rules live in that function so they can be tested without a
/// running Shell; this trait only reads the facts.
trait ShellOwnerProbe {
    type ProcessPin;
    fn name_owner(&self, name: &str) -> Option<String>;
    fn connection_identity(&self, owner: &str) -> Option<(u32, u32)>;
    fn current_uid(&self) -> u32;
    fn pin_process(&self, pid: u32) -> Option<Self::ProcessPin>;
    fn process_still_pinned(&self, pid: u32, pin: &Self::ProcessPin) -> bool;
    fn trusted_shell(&self, pid: u32) -> bool;
    fn helper_version(&self, owner: &str) -> Option<u32>;
}

fn select_shell_owner<P: ShellOwnerProbe>(probe: &P, min_version: Option<u32>) -> Option<String> {
    let (owner, version) = attest_shell_owner(probe, min_version.is_some())?;
    min_version
        .is_none_or(|minimum| version.is_some_and(|version| version >= minimum))
        .then_some(owner)
}

/// The helper is trusted only when its unique owner is also the owner of
/// `org.gnome.Shell`, belongs to this user, and is hosted by an attested Shell
/// process. A second genuine `gnome-shell` of the same user (a nested or
/// development Shell) therefore cannot serve the helper for the session's
/// compositor. Every name and credential check is repeated after the optional
/// version call, so a re-owned name or recycled PID refuses and a returned
/// version belongs to the attested owner.
fn attest_shell_owner<P: ShellOwnerProbe>(
    probe: &P,
    read_version: bool,
) -> Option<(String, Option<u32>)> {
    let unique_owner = |name: &str| {
        probe
            .name_owner(name)
            .filter(|owner| owner.starts_with(':'))
    };
    let owner = unique_owner(DEST)?;
    if unique_owner(COMPOSITOR_DEST)? != owner {
        return None;
    }

    let (pid, uid) = probe.connection_identity(&owner)?;
    if uid != probe.current_uid() {
        return None;
    }
    let pin = probe.pin_process(pid)?;
    if !probe.trusted_shell(pid) {
        return None;
    }

    // A verified helper whose `GetVersion` fails still attests, with no
    // version, so a version-gated caller can tell it from no helper at all.
    let version = if read_version {
        probe.helper_version(&owner)
    } else {
        None
    };

    if unique_owner(DEST)? != owner
        || unique_owner(COMPOSITOR_DEST)? != owner
        || probe.connection_identity(&owner)? != (pid, uid)
        || !probe.trusted_shell(pid)
        || !probe.process_still_pinned(pid, &pin)
    {
        return None;
    }
    Some((owner, version))
}

/// The live session bus, with every call sharing the caller's `deadline`.
struct SessionShellProbe {
    deadline: Instant,
    /// Give `GetVersion` only half the time left (window capture), so a
    /// helper that never answers still gets the owner recheck after it.
    recheck_after_version_timeout: bool,
}

impl ShellOwnerProbe for SessionShellProbe {
    type ProcessPin = std::fs::File;

    fn name_owner(&self, name: &str) -> Option<String> {
        let raw = transport::call(
            DBUS_DEST,
            DBUS_PATH,
            &format!("{DBUS_IFACE}.GetNameOwner"),
            &[name.to_owned()],
            self.deadline,
        )?;
        parse_quoted_string(&raw)
    }

    fn connection_identity(&self, owner: &str) -> Option<(u32, u32)> {
        let scalar = |method: &str| {
            let raw = transport::call(
                DBUS_DEST,
                DBUS_PATH,
                &format!("{DBUS_IFACE}.{method}"),
                &[owner.to_owned()],
                self.deadline,
            )?;
            parse_first_u32(&raw)
        };
        Some((
            scalar("GetConnectionUnixProcessID")?,
            scalar("GetConnectionUnixUser")?,
        ))
    }

    fn current_uid(&self) -> u32 {
        current_uid()
    }

    /// An open `/proc/PID` directory: if the process exits and its PID is
    /// reused, the directory reached by that path is a different inode.
    fn pin_process(&self, pid: u32) -> Option<std::fs::File> {
        let process_directory = std::fs::File::open(format!("/proc/{pid}")).ok()?;
        process_directory
            .metadata()
            .ok()?
            .is_dir()
            .then_some(process_directory)
    }

    fn process_still_pinned(&self, pid: u32, pin: &std::fs::File) -> bool {
        let (Ok(pinned), Ok(current)) = (pin.metadata(), std::fs::metadata(format!("/proc/{pid}")))
        else {
            return false;
        };
        current.dev() == pinned.dev() && current.ino() == pinned.ino()
    }

    fn trusted_shell(&self, pid: u32) -> bool {
        is_trusted_gnome_shell(pid)
    }

    fn helper_version(&self, owner: &str) -> Option<u32> {
        let raw = transport::call(
            owner,
            PATH,
            &format!("{IFACE}.GetVersion"),
            &[],
            if self.recheck_after_version_timeout {
                version_call_deadline(Instant::now(), self.deadline)
            } else {
                self.deadline
            },
        )?;
        parse_first_u32(&raw)
    }
}

/// `GetVersion` gets half the time left, so the owner recheck after it can
/// still run when a helper never answers: a verified helper that times out
/// reports no version rather than looking like no helper.
fn version_call_deadline(now: Instant, deadline: Instant) -> Instant {
    now + deadline.saturating_duration_since(now) / 2
}

fn is_trusted_gnome_shell(pid: u32) -> bool {
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok();
    if comm.as_deref().map(str::trim) != Some("gnome-shell") {
        return false;
    }
    crate::proc_fs::running_executable(pid)
        .is_some_and(|exe| exe.is_system_program(&["gnome-shell"]))
}

/// The outcome of a per-window capture through the GNOME helper.
#[derive(Debug, PartialEq, Eq)]
pub enum WindowCapture {
    /// No verified helper: the caller may take another route.
    NoHelper,
    /// A verified helper older than API 9, or one whose `GetVersion` failed
    /// (`api: None`). It cannot capture one window's own actor.
    HelperTooOld {
        api: Option<u32>,
    },
    /// The helper can capture windows but refused this one (minimized,
    /// closed, wrong owner, locked screen).
    Unavailable,
    Frame(RgbaFrame),
}

/// The verified helper owner, if that owner reports API 9 or newer.
fn window_capture_owner<P: ShellOwnerProbe>(probe: &P) -> Result<String, WindowCapture> {
    match attest_shell_owner(probe, true) {
        None => Err(WindowCapture::NoHelper),
        Some((owner, Some(api))) if api >= WINDOW_CAPTURE_API_VERSION => Ok(owner),
        Some((_, api)) => Err(WindowCapture::HelperTooOld { api }),
    }
}

/// Capture one window's compositor actor without activating it. Covered
/// windows keep their own content, so no stage crop is involved. The image is
/// the window's logical frame, the frame its window coordinates are in.
pub fn screenshot_window(id: u64, pid: Option<u32>) -> WindowCapture {
    let deadline = operation_deadline(CAPTURE_CAP);
    let probe = SessionShellProbe {
        deadline,
        recheck_after_version_timeout: true,
    };
    let owner = match window_capture_owner(&probe) {
        Ok(owner) => owner,
        Err(outcome) => return outcome,
    };
    let Ok(id) = u32::try_from(id) else {
        return WindowCapture::Unavailable;
    };
    let frame = || frame_size(&owner, id, pid, deadline);
    let Some(before) = frame() else {
        return WindowCapture::Unavailable;
    };
    let png = transport::call(
        &owner,
        PATH,
        &format!("{IFACE}.CaptureWindow"),
        &[id.to_string(), pid.unwrap_or(0).to_string()],
        deadline,
    )
    .and_then(|raw| decode_capture(&raw));
    png.filter(|_| frame() == Some(before))
        .and_then(|png| to_logical_frame(png, before))
        .map_or(WindowCapture::Unavailable, WindowCapture::Frame)
}

/// The logical frame size Shell reports for exactly this window.
fn frame_size(owner: &str, id: u32, pid: Option<u32>, deadline: Instant) -> Option<(u32, u32)> {
    let raw = transport::call(owner, PATH, &format!("{IFACE}.GetRects"), &[], deadline)?;
    let window = select_window(parse_windows(&raw, pid)?, Some(u64::from(id)))?;
    Some((window.width, window.height))
}

/// Whether `pixels` is `frame` at one scale, each side rounded to a whole
/// pixel, as the helper rounds `frame * resource_scale`.
fn uniformly_scaled(pixels: (u32, u32), frame: (u32, u32)) -> bool {
    if pixels.0 == 0 || pixels.1 == 0 || frame.0 == 0 || frame.1 == 0 {
        return false;
    }
    let scales = |pixels: u32, frame: u32| {
        let (pixels, frame) = (f64::from(pixels), f64::from(frame));
        ((pixels - 0.5) / frame, (pixels + 0.5) / frame)
    };
    let (x_low, x_high) = scales(pixels.0, frame.0);
    let (y_low, y_high) = scales(pixels.1, frame.1);
    x_low.max(y_low) <= x_high.min(y_high)
}

/// An actor capture resized to the window's logical frame. Mutter renders a
/// window at its resource scale, the output scale rounded up (2 on a 150%
/// output), while window coordinates are logical: a pixel read off the raw
/// capture names another spot. `None` when the image is not the frame at one
/// scale, which means the window changed under the capture.
fn to_logical_frame(png: Vec<u8>, frame: (u32, u32)) -> Option<RgbaFrame> {
    let pixels = cua_driver_core::image_utils::png_dimensions(&png).ok()?;
    if !uniformly_scaled(pixels, frame) {
        return None;
    }
    let image = RgbaFrame::from_png(&png).ok()?;
    image
        .map_to_geometry(frame, image::imageops::FilterType::Lanczos3)
        .ok()
}

/// Preview-sized pixels of one window, downscaled in the compositor, plus the
/// window's logical frame size. `None` when the helper is older than API 10
/// or refuses; callers then take the full-size capture path.
pub fn screenshot_window_preview(id: u64, pid: u32, max_dimension: u32) -> Option<RawCapture> {
    let id = u32::try_from(id).ok()?;
    let deadline = operation_deadline(CAPTURE_CAP);
    let owner = shell_owner_with_min_version(Some(WINDOW_PREVIEW_API_VERSION), deadline)?;
    let frame = frame_size(&owner, id, Some(pid), deadline)?;
    let raw = transport::call(
        &owner,
        PATH,
        &format!("{IFACE}.CaptureWindowPreview"),
        &[id.to_string(), pid.to_string(), max_dimension.to_string()],
        deadline,
    )?;
    let png = decode_capture(&raw)?;
    // The helper reports the frame at the actor's resource scale.
    let backing = parse_preview_dimensions(&raw)?;
    if !uniformly_scaled(backing, frame) || frame_size(&owner, id, Some(pid), deadline)? != frame {
        return None;
    }
    // A capture under the cap is not downscaled, so it is still the backing size.
    let pixels = cua_driver_core::image_utils::png_dimensions(&png).ok()?;
    let image = if pixels.0 > frame.0 || pixels.1 > frame.1 {
        to_logical_frame(png, frame)?
    } else {
        RgbaFrame::from_png(&png).ok()?
    };
    Some(RawCapture {
        image,
        native: frame,
    })
}

/// The `uint32 W, uint32 H` after the PNG in a `CaptureWindowPreview` reply.
fn parse_preview_dimensions(raw: &str) -> Option<(u32, u32)> {
    let tail = &raw[raw.rfind('\'')? + 1..];
    let mut values = tail.split("uint32").skip(1).map(|part| {
        part.trim_matches(|c: char| !c.is_ascii_digit())
            .parse::<u32>()
    });
    let width = values.next()?.ok()?;
    let height = values.next()?.ok()?;
    (values.next().is_none() && width > 0 && height > 0).then_some((width, height))
}

/// Capture the GNOME stage through the compositor helper.
///
/// Mutter does not expose wlroots screencopy protocols, and its one-shot
/// Screenshot portal may reject an unregistered command-line process. The
/// opt-in helper already runs inside Shell for geometry and activation, so it
/// can use Shell's screenshot API without confusing a stable Wayland window id
/// for an X11 drawable.
pub fn screenshot_display() -> Option<RgbaFrame> {
    let raw = gdbus_call("Capture", &[], operation_deadline(CAPTURE_CAP))?;
    RgbaFrame::from_png(&decode_capture(&raw)?).ok()
}

/// Capture the GNOME stage only when the helper owner and current browser API
/// have passed the same compositor-attestation checks used for mutation.
pub fn trusted_screenshot_display() -> Option<RgbaFrame> {
    let raw = trusted_gdbus_call("Capture", &[], operation_deadline(CAPTURE_CAP))?;
    RgbaFrame::from_png(&decode_capture(&raw)?).ok()
}

fn decode_capture(raw: &str) -> Option<Vec<u8>> {
    use base64::{engine::general_purpose::STANDARD as B64, Engine as _};

    let start = raw.find('\'')? + 1;
    let end = raw.rfind('\'')?;
    if end <= start {
        return None;
    }
    B64.decode(&raw[start..end]).ok()
}

/// Screen origin of the exact compositor frame `window_id` owned by `pid`.
/// A zero `window_id` is a PID-only query and needs the PID to own exactly
/// one window: another window's origin would place every element wrongly.
///
/// `Backend::Wlr` crops the Shell stage to this same frame rectangle, and
/// GTK 4's AT-SPI `CoordType::Window` coordinates are relative to that frame.
/// GTK 3 and Chromium measure from their surface instead: see
/// [`window_placement`].
pub fn window_origin(pid: u32, window_id: u64) -> Option<(i32, i32)> {
    let raw = gdbus_call("GetRects", &[], operation_deadline(CALL_CAP))?;
    parse_window_origin(&raw, pid, window_id)
}

fn parse_window_origin(raw: &str, pid: u32, window_id: u64) -> Option<(i32, i32)> {
    let window = select_window(
        parse_windows(raw, Some(pid))?,
        (window_id != 0).then_some(window_id),
    )?;
    Some((window.x, window.y))
}

/// [`Placement`] of the exact window `window_id` owned by `pid`.
pub(crate) fn window_placement(pid: u32, window_id: u64) -> Option<Placement> {
    let raw = gdbus_call("GetRects", &[], operation_deadline(CALL_CAP))?;
    parse_window_placement(&raw, pid, window_id)
}

fn parse_window_placement(raw: &str, pid: u32, window_id: u64) -> Option<Placement> {
    let windows = parse_shell_windows(raw, Some(pid))?;
    let window = sole(
        windows
            .into_iter()
            .filter(|window| window.info.xid == window_id),
    )?;
    let info = window.info;
    Some(Placement {
        frame: (info.x, info.y, info.width, info.height),
        surface: window.surface?,
    })
}

/// The one window matching `window_id`, or the only window when no ID is
/// given. A duplicated ID is not authoritative.
fn select_window(windows: Vec<WindowInfo>, window_id: Option<u64>) -> Option<WindowInfo> {
    let wanted = |window: &WindowInfo| window_id.is_none_or(|id| window.xid == id);
    sole(windows.into_iter().filter(wanted))
}

/// Whether window enumeration has already verified a helper in this session.
pub(crate) fn session_has_helper() -> bool {
    super::compositor_peer::session().shell
}

/// Fallible GNOME Shell window enumeration via the verified WinRects helper.
///
/// Returns `Ok(None)` when the helper has not been observed on this session
/// (for example, on non-GNOME compositors or GNOME without the extension
/// installed). Returns `Err` when a verified helper is owned and `GetRects`
/// fails or returns malformed data, or when a previously verified helper
/// becomes unreachable.
pub fn list_windows_checked(filter_pid: Option<u32>) -> anyhow::Result<Option<Vec<WindowInfo>>> {
    list_windows_checked_within(filter_pid, operation_deadline(CALL_CAP))
}

fn list_windows_checked_within(
    filter_pid: Option<u32>,
    deadline: Instant,
) -> anyhow::Result<Option<Vec<WindowInfo>>> {
    let Some(owner) = shell_owner(false, deadline) else {
        if session_has_helper() {
            anyhow::bail!("GNOME Shell helper became unavailable");
        }
        return Ok(None);
    };
    super::compositor_peer::session().shell = true;
    let raw = transport::call(&owner, PATH, &format!("{IFACE}.GetRects"), &[], deadline)
        .ok_or_else(|| anyhow::anyhow!("GNOME Shell helper GetRects call failed"))?;
    let windows = parse_windows(&raw, filter_pid)
        .ok_or_else(|| anyhow::anyhow!("GNOME Shell helper GetRects returned invalid data"))?;
    Ok(Some(windows))
}

/// Enumerate GNOME Shell toplevels when the compositor helper is available.
///
/// AT-SPI remains the source of accessibility elements, but it is a poor
/// source of truth for desktop window discovery: one unresponsive application
/// can exhaust the bounded registry walk and hide every healthy toplevel. The
/// shell already owns the authoritative stacking list, geometry, visibility,
/// title, and PID, so use that metadata directly for `list_windows`.
pub fn list_windows(filter_pid: Option<u32>) -> Option<Vec<WindowInfo>> {
    list_windows_checked(filter_pid).ok().flatten()
}

/// Share the caller's deadline across owner verification and `GetRects`.
pub(crate) fn list_windows_within(
    filter_pid: Option<u32>,
    deadline: Instant,
) -> Option<Vec<WindowInfo>> {
    if Instant::now() >= deadline {
        return None;
    }
    list_windows_checked_within(filter_pid, deadline)
        .ok()
        .flatten()
}

/// Shell stable sequences are u32. Wider values, such as the AT-SPI fallback
/// handles (`pid << 16`), are never passed to `Activate`.
fn shell_sequence_id(window_id: u64) -> Option<u32> {
    u32::try_from(window_id).ok()
}

/// Fresh focus readback for one exact window ID.
fn exact_window_focused(windows: &[ShellWindow], window_id: u32) -> bool {
    let named = |window: &&ShellWindow| window.info.xid == u64::from(window_id);
    sole(windows.iter().filter(named)).is_some_and(|window| window.focused)
}

/// Enumerate exact browser-window ids for one process through the verified
/// GNOME Shell helper. `None` means no trusted helper is available; an empty
/// vector means the trusted helper found no owned windows.
pub fn trusted_window_ids_for_pid(pid: u32) -> Option<Vec<u64>> {
    Some(
        trusted_shell_windows(Some(pid), operation_deadline(CALL_CAP))?
            .into_iter()
            .map(|window| window.info.xid)
            .collect(),
    )
}

/// [`trusted_window_ids_for_pid`] without the popups the process has open: an
/// open menu belongs to one of its windows and is not another one.
pub(crate) fn trusted_top_level_ids_for_pid(pid: u32) -> Option<Vec<u64>> {
    let windows = trusted_shell_windows(Some(pid), operation_deadline(CALL_CAP))?;
    Some(top_level_ids(&windows))
}

fn top_level_ids(windows: &[ShellWindow]) -> Vec<u64> {
    let top_levels = windows.iter().filter(|window| !window.popup);
    top_levels.map(|window| window.info.xid).collect()
}

/// The keyboard as GNOME Shell knows it: the active layout's index in the
/// keymap, when the Shell can say, and the lock and modifier keys. `None`
/// without a verified helper of [`KEYBOARD_API_VERSION`].
#[cfg(feature = "portal-input")]
pub(super) fn keyboard() -> Option<(Option<u32>, LockKeys)> {
    let deadline = operation_deadline(CALL_CAP);
    let owner = shell_owner_with_min_version(Some(KEYBOARD_API_VERSION), deadline)?;
    let method = format!("{IFACE}.GetKeyboard");
    parse_keyboard(&transport::call(&owner, PATH, &method, &[], deadline)?)
}

#[cfg(feature = "portal-input")]
fn parse_keyboard(raw: &str) -> Option<(Option<u32>, LockKeys)> {
    let keyboard: serde_json::Value = serde_json::from_str(raw).ok()?;
    let flag = |field: &str| keyboard.get(field)?.as_bool();
    let layout = keyboard.get("layout").and_then(serde_json::Value::as_u64);
    Some((
        layout.and_then(|layout| u32::try_from(layout).ok()),
        LockKeys {
            caps: flag("caps")?,
            num: flag("num")?,
            modifier_held: flag("modifier_held")?,
        },
    ))
}

/// The window the verified Shell owner reports focused, `None` when none is.
/// A focused ID the snapshot lists twice is not authoritative.
pub fn trusted_focus(deadline: Instant) -> anyhow::Result<Option<(Option<u32>, u64)>> {
    focused_window(
        &trusted_shell_windows(None, deadline)
            .ok_or_else(|| anyhow::anyhow!("the verified GNOME Shell helper API is unavailable"))?,
    )
}

fn focused_window(windows: &[ShellWindow]) -> anyhow::Result<Option<(Option<u32>, u64)>> {
    let Some(focused) = windows.iter().find(|window| window.focused) else {
        return Ok(None);
    };
    let id = focused.info.xid;
    if windows
        .iter()
        .filter(|window| window.info.xid == id)
        .count()
        > 1
    {
        anyhow::bail!("GNOME Shell listed focused window {id} more than once");
    }
    Ok(Some((focused.info.pid, id)))
}

fn trusted_shell_windows(filter_pid: Option<u32>, deadline: Instant) -> Option<Vec<ShellWindow>> {
    let raw = trusted_gdbus_call("GetRects", &[], deadline)?;
    parse_shell_windows(&raw, filter_pid)
}

/// Ask GNOME Shell to focus and raise one stable-sequence window.
///
/// Returns `false` when the helper is absent, the id is unknown, or Shell did
/// not confirm focus. Callers must not inject global libei input unless this
/// returns true: portal input is focus-bound and otherwise targets whichever
/// application the user happened to be using.
pub fn activate_window(window_id: u64) -> bool {
    let Some(window_id) = shell_sequence_id(window_id) else {
        return false;
    };
    let deadline = operation_deadline(FOCUS_CONFIRM);
    let accepted = gdbus_call("Activate", &[window_id.to_string()], deadline)
        .is_some_and(|output| output.trim_start().starts_with("(true,"));
    accepted && focus_confirmed(deadline, |deadline| window_is_focused(window_id, deadline))
}

fn focus_confirmed(deadline: Instant, mut focused: impl FnMut(Instant) -> bool) -> bool {
    cua_driver_core::desktop_state::foreground::confirm(deadline, |deadline| {
        Ok::<_, ()>(focused(deadline))
    })
    .unwrap_or(false)
}

/// Activate exact window `window_id` of `pid` through the verified Shell
/// owner and read the focus back by `deadline`.
pub fn trusted_focus_window(pid: u32, window_id: u64, deadline: Instant) -> anyhow::Result<()> {
    let accepted = shell_sequence_id(window_id).is_some_and(|id| {
        trusted_gdbus_call("Activate", &[id.to_string()], deadline)
            .is_some_and(|output| output.trim_start().starts_with("(true,"))
    });
    let confirmed = accepted
        && cua_driver_core::desktop_state::foreground::confirm_focus(
            deadline,
            (Some(pid), window_id),
            trusted_focus,
        );
    if !confirmed {
        anyhow::bail!("GNOME Shell did not confirm activation of exact window {window_id}");
    }
    Ok(())
}

fn window_is_focused(window_id: u32, deadline: Instant) -> bool {
    let Some(raw) = gdbus_call("GetRects", &[], deadline) else {
        return false;
    };
    parse_shell_windows(&raw, None).is_some_and(|windows| exact_window_focused(&windows, window_id))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WindowFrameFailure {
    HelperUnavailable,
    HelperTooOld {
        api: Option<u32>,
    },
    InvalidArguments(String),
    WindowNotFound,
    WindowPidMismatch {
        actual: Option<u32>,
        detail: Option<String>,
    },
    WindowMinimized(String),
    FrameNotSettable {
        reason: &'static str,
        detail: String,
    },
    Failed(String),
    Uncertain(String),
}

fn window_frame_owner<P: ShellOwnerProbe>(probe: &P) -> Result<String, WindowFrameFailure> {
    match attest_shell_owner(probe, true) {
        Some((owner, Some(api))) if api >= MOVE_RESIZE_API_VERSION => Ok(owner),
        Some((_owner, api)) => Err(WindowFrameFailure::HelperTooOld { api }),
        None => Err(WindowFrameFailure::HelperUnavailable),
    }
}

fn resolve_frame_owner_and_id<P: ShellOwnerProbe>(
    probe: &P,
    window_id: u64,
) -> Result<(String, u32), WindowFrameFailure> {
    let owner = window_frame_owner(probe)?;
    let id = shell_sequence_id(window_id).ok_or(WindowFrameFailure::WindowNotFound)?;
    Ok((owner, id))
}

fn verify_frame_target_owner(
    windows: &[ShellWindow],
    window_id: u32,
    expected_pid: u32,
) -> Result<[f64; 4], WindowFrameFailure> {
    let Some(window) = sole(
        windows
            .iter()
            .filter(|window| window.info.xid == u64::from(window_id)),
    ) else {
        return Err(WindowFrameFailure::WindowNotFound);
    };
    match window.info.pid {
        Some(actual) if actual == expected_pid => {}
        Some(actual) => {
            return Err(WindowFrameFailure::WindowPidMismatch {
                actual: Some(actual),
                detail: None,
            });
        }
        None => return Err(WindowFrameFailure::WindowNotFound),
    }
    if window.popup {
        return Err(WindowFrameFailure::FrameNotSettable {
            reason: "frame_not_settable",
            detail: "popup window cannot be moved or resized".into(),
        });
    }
    let info = &window.info;
    Ok([
        f64::from(info.x),
        f64::from(info.y),
        f64::from(info.width),
        f64::from(info.height),
    ])
}

fn parse_move_resize_reply(raw: &str) -> Result<(), WindowFrameFailure> {
    let reply: serde_json::Value = serde_json::from_str(raw).map_err(|error| {
        WindowFrameFailure::Uncertain(format!(
            "WinRects MoveResize returned invalid JSON: {error}"
        ))
    })?;
    match reply.get("ok").and_then(serde_json::Value::as_bool) {
        Some(true) => return Ok(()),
        Some(false) => {}
        None => {
            return Err(WindowFrameFailure::Uncertain(
                "WinRects MoveResize reply lacks a boolean ok field".into(),
            ));
        }
    }
    let code = reply
        .get("error")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("move_resize_failed");
    let detail = reply
        .get("message")
        .and_then(serde_json::Value::as_str)
        .filter(|msg| !msg.is_empty())
        .unwrap_or(code)
        .to_owned();
    match code {
        "window_not_found" => Err(WindowFrameFailure::WindowNotFound),
        "owner_mismatch" => {
            let actual = reply
                .get("actual_pid")
                .and_then(serde_json::Value::as_u64)
                .and_then(|value| u32::try_from(value).ok());
            Err(WindowFrameFailure::WindowPidMismatch {
                actual,
                detail: Some(detail),
            })
        }
        "invalid_size" => Err(WindowFrameFailure::InvalidArguments(detail)),
        "minimized" => Err(WindowFrameFailure::WindowMinimized(detail)),
        "fullscreen" => Err(WindowFrameFailure::FrameNotSettable {
            reason: "window_fullscreen",
            detail,
        }),
        "maximized" => Err(WindowFrameFailure::FrameNotSettable {
            reason: "window_maximized",
            detail,
        }),
        "not_movable" | "not_resizable" => Err(WindowFrameFailure::FrameNotSettable {
            reason: "frame_not_settable",
            detail,
        }),
        _ => Err(WindowFrameFailure::Failed(detail)),
    }
}

/// Move and resize one exact top-level window frame through the verified GNOME
/// Shell WinRects helper (`org.cua.WinRects.MoveResize`).
///
/// Returns the frame from the attested `GetRects` snapshot used to reject
/// popups and owner mismatches. GNOME Shell re-verifies `pid` atomically
/// before mutating the window.
pub(crate) fn request_window_frame(
    window_id: u64,
    pid: u32,
    [x, y, width, height]: [i32; 4],
) -> Result<[f64; 4], WindowFrameFailure> {
    let deadline = operation_deadline(CALL_CAP);
    let probe = SessionShellProbe {
        deadline,
        recheck_after_version_timeout: true,
    };
    let (owner, id) = resolve_frame_owner_and_id(&probe, window_id)?;
    let rects_raw = transport::call(&owner, PATH, &format!("{IFACE}.GetRects"), &[], deadline)
        .ok_or_else(|| {
            WindowFrameFailure::Failed("GNOME Shell helper GetRects call failed".into())
        })?;
    let windows = parse_shell_windows(&rects_raw, None).ok_or_else(|| {
        WindowFrameFailure::Failed("GNOME Shell helper GetRects returned invalid data".into())
    })?;
    let before = verify_frame_target_owner(&windows, id, pid)?;
    let args = [
        id.to_string(),
        pid.to_string(),
        x.to_string(),
        y.to_string(),
        width.to_string(),
        height.to_string(),
    ];
    if Instant::now() >= deadline {
        return Err(WindowFrameFailure::Failed(
            "GNOME Shell helper MoveResize timed out before dispatch".into(),
        ));
    }
    let reply = transport::call(
        &owner,
        PATH,
        &format!("{IFACE}.MoveResize"),
        &args,
        deadline,
    )
    .ok_or_else(|| {
        WindowFrameFailure::Uncertain(
            "GNOME Shell helper MoveResize reply was lost or failed after dispatch".into(),
        )
    })?;
    parse_move_resize_reply(&reply)?;
    Ok(before)
}

fn parse_windows(raw: &str, filter_pid: Option<u32>) -> Option<Vec<WindowInfo>> {
    Some(
        parse_shell_windows(raw, filter_pid)?
            .into_iter()
            .map(|window| window.info)
            .collect(),
    )
}

fn parse_shell_windows(raw: &str, filter_pid: Option<u32>) -> Option<Vec<ShellWindow>> {
    let windows: Vec<serde_json::Value> = serde_json::from_str(raw).ok()?;
    let window = |window| shell_window(&window, filter_pid);
    Some(windows.into_iter().filter_map(window).collect())
}

/// One window of a `GetRects` reply. `None` for a window of another process
/// than `filter_pid`, or one without a usable identity and frame.
fn shell_window(window: &serde_json::Value, filter_pid: Option<u32>) -> Option<ShellWindow> {
    let unsigned = |field: &str| window.get(field)?.as_u64();
    let size = |field: &str| u32::try_from(unsigned(field)?).ok();
    let position = |field: &str| i32::try_from(window.get(field)?.as_i64()?).ok();
    let flag = |field: &str| window.get(field)?.as_bool();

    let pid = size("pid").filter(|&pid| filter_pid.is_none_or(|wanted| wanted == pid))?;
    let (width, height) = (size("w")?, size("h")?);
    let sized = width > 0 && height > 0;
    let title = window.get("title").and_then(serde_json::Value::as_str);
    let title = title.unwrap_or_default().to_owned();
    Some(ShellWindow {
        info: WindowInfo {
            xid: unsigned("id")?.max(1),
            pid: Some(pid),
            app_name: title.clone(),
            title,
            is_on_screen: sized
                && flag("visible").unwrap_or(true)
                && !flag("minimized").unwrap_or(false),
            z_index: unsigned("stacking").and_then(|value| usize::try_from(value).ok()),
            x: position("x")?,
            y: position("y")?,
            width,
            height,
        },
        focused: flag("focused").unwrap_or(false),
        popup: flag("popup").unwrap_or(false),
        surface: position("buffer_x").zip(position("buffer_y")),
    })
}

/// Send one cursor command. Best effort: a helper that is gone or refuses
/// leaves only the drawn cursor behind.
fn cursor(method: &str, args: &[String]) -> bool {
    gdbus_call(method, args, operation_deadline(CALL_CAP)).is_some()
}

/// Glide the agent cursor to screen `(x, y)`.
pub fn move_cursor(x: i32, y: i32) -> bool {
    cursor("MoveCursor", &[x.to_string(), y.to_string()])
}

/// Snap + pulse the agent cursor at screen `(x, y)` (a click indicator).
pub fn click_pulse(x: i32, y: i32) -> bool {
    cursor("ClickPulse", &[x.to_string(), y.to_string()])
}

/// Set the stable session-specific fill color for the compositor cursor.
pub fn set_cursor_color(fill_color: &str) -> bool {
    cursor("SetCursorColor", &[fill_color.to_owned()])
}

/// Set the compositor cursor's resting motion and glow. Helper API 11.
pub fn set_cursor_look(look_json: &str) -> bool {
    cursor("SetCursorLook", &[look_json.to_owned()])
}

/// Play a move, given as timed positions, on the compositor cursor. Helper
/// API 11.
pub fn play_cursor_path(track_json: &str) -> bool {
    cursor("PlayCursorPath", &[track_json.to_owned()])
}

/// Set the renderer-visible public session label for the compositor cursor.
pub fn set_session_label(label: &str) -> bool {
    cursor("SetSessionLabel", &[label.to_owned()])
}

/// Hide the agent cursor. Returns whether the verified helper accepted the call.
pub fn hide_cursor() -> bool {
    cursor("HideCursor", &[])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_window_list_deadline_skips_the_session_lock() {
        let (tx, rx) = std::sync::mpsc::channel();
        let session = crate::wayland::compositor_peer::session();
        let deadline = Instant::now();
        let reader = std::thread::spawn(move || {
            tx.send(list_windows_within(None, deadline).is_none())
                .unwrap();
        });
        let result = rx.recv_timeout(CALL_CAP / 2);
        drop(session);
        reader.join().unwrap();
        assert_eq!(result, Ok(true));
    }

    #[test]
    fn expired_checked_enumeration_refuses_when_helper_was_verified() {
        struct ResetShell(bool);
        impl Drop for ResetShell {
            fn drop(&mut self) {
                crate::wayland::compositor_peer::session().shell = self.0;
            }
        }
        let prev = {
            let mut session = crate::wayland::compositor_peer::session();
            let prev = session.shell;
            session.shell = true;
            prev
        };
        let _reset = ResetShell(prev);
        let err = list_windows_checked_within(None, Instant::now()).expect_err(
            "an expired deadline with a known helper must refuse instead of falling through",
        );
        assert!(
            err.to_string()
                .contains("GNOME Shell helper became unavailable"),
            "{err:#}"
        );
    }

    #[test]
    fn a_shell_whose_binary_was_replaced_is_judged_by_its_running_image() {
        use std::os::unix::fs::MetadataExt;
        let (program, _before, after) =
            crate::proc_fs::tests::replaced_program("gnome-shell", false).expect("spawn");
        let pid = program.child.id();
        let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).expect("comm");
        assert_eq!(comm.trim(), "gnome-shell");
        let root_owned = after.metadata.as_ref().expect("image").uid() == 0;
        assert_eq!(is_trusted_gnome_shell(pid), root_owned);
    }

    #[test]
    fn preview_timestamp_does_not_change_pixels_or_frame_identity() {
        use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
        let first = B64.decode("iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAYAAABytg0kAAAAE3RFWHRDcmVhdGlvbiBUaW1lAGZpcnN0muU4QwAAABl0RVh0U29mdHdhcmUAZ25vbWUtc2NyZWVuc2hvdO8Dvz4AAAAUSURBVHicY5SLqvjPwMDAwMQABQAczgHzr55lzgAAAABJRU5ErkJggg==").unwrap();
        let second = B64.decode("iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAYAAABytg0kAAAAFHRFWHRDcmVhdGlvbiBUaW1lAHNlY29uZKzNUcIAAAAZdEVYdFNvZnR3YXJlAGdub21lLXNjcmVlbnNob3TvA78+AAAAFElEQVR4nGOUi6r4z8DAwMDEAAUAHM4B86+eZc4AAAAASUVORK5CYII=").unwrap();
        // Creation Time metadata must not affect equality or re-encoding.
        let frame = RgbaFrame::from_png(&first).unwrap();
        assert_eq!(frame, RgbaFrame::from_png(&second).unwrap());
        let mut malformed = first;
        malformed[8..12].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(RgbaFrame::from_png(&malformed).is_err());
    }

    fn solid_png(width: u32, height: u32) -> Vec<u8> {
        let image = image::RgbaImage::from_pixel(width, height, image::Rgba([255, 0, 0, 255]));
        let mut out = std::io::Cursor::new(Vec::new());
        image.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    #[test]
    fn a_window_rendered_at_its_resource_scale_is_one_scale_of_its_frame() {
        // GNOME 48 at 150% renders a 400x337 frame at resource scale 2, and the
        // helper rounds each side of frame * scale.
        assert!(uniformly_scaled((800, 674), (400, 337)));
        assert!(uniformly_scaled((601, 507), (401, 338)));
        assert!(uniformly_scaled((400, 337), (400, 337)));
        // A window resized between the frame read and the capture.
        assert!(!uniformly_scaled((800, 674), (500, 337)));
        assert!(!uniformly_scaled((0, 674), (400, 337)));
        assert!(!uniformly_scaled((800, 674), (0, 337)));
    }

    #[test]
    fn a_scaled_window_capture_is_returned_in_its_logical_frame() {
        let frame = to_logical_frame(solid_png(800, 674), (400, 337)).unwrap();
        assert_eq!(frame.dimensions().unwrap(), (400, 337));
        let unscaled = solid_png(400, 337);
        assert_eq!(
            to_logical_frame(unscaled.clone(), (400, 337)),
            Some(RgbaFrame::from_png(&unscaled).unwrap())
        );
        assert_eq!(to_logical_frame(solid_png(800, 674), (500, 337)), None);
    }

    #[test]
    fn preview_reply_carries_full_size_dimensions() {
        let raw = "('cG5n', uint32 1600, uint32 900)";
        assert_eq!(decode_capture(raw), Some(b"png".to_vec()));
        assert_eq!(parse_preview_dimensions(raw), Some((1600, 900)));
        assert_eq!(
            parse_preview_dimensions("('cG5n', uint32 0, uint32 900)"),
            None
        );
        assert_eq!(parse_preview_dimensions("('cG5n',)"), None);
        assert_eq!(
            parse_preview_dimensions("('cG5n', uint32 1, uint32 2, uint32 3)"),
            None
        );
    }

    const EXTENSION_SOURCE: &str =
        include_str!("../../../../../wayland-helper/winrects@cua/extension.js");
    const EXTENSION_METADATA: &str =
        include_str!("../../../../../wayland-helper/winrects@cua/metadata.json");

    #[test]
    fn rejects_malformed_or_display_formatted_snapshots() {
        for raw in ["not JSON", "{}", "('[{\"pid\":6079,\"x\":14,\"y\":12}]',)"] {
            assert!(parse_shell_windows(raw, None).is_none());
            assert!(parse_window_origin(raw, 6079, 0).is_none());
        }
    }

    #[test]
    fn parses_and_filters_shell_windows() {
        let raw = r#"[{"id":46,"pid":6079,"title":"Sentinel's window","x":66,"y":32,"w":958,"h":736,"focused":true,"minimized":false,"visible":true,"stacking":2},{"id":47,"pid":6080,"title":"Hidden","x":0,"y":0,"w":100,"h":100,"minimized":true,"visible":false,"stacking":1}]"#;
        let windows = parse_windows(raw, Some(6079)).expect("valid helper response");
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].xid, 46);
        assert_eq!(windows[0].pid, Some(6079));
        assert_eq!(windows[0].title, "Sentinel's window");
        assert_eq!((windows[0].x, windows[0].y), (66, 32));
        assert_eq!((windows[0].width, windows[0].height), (958, 736));
        assert!(windows[0].is_on_screen);
        assert_eq!(windows[0].z_index, Some(2));
    }

    #[test]
    fn accessibility_origin_matches_the_frame_cropped_screenshot() {
        let raw = r#"[{"id":46,"pid":6079,"title":"Floating GTK","x":14,"y":12,"w":560,"h":736,"buffer_x":0,"buffer_y":0}]"#;

        assert_eq!(parse_window_origin(raw, 6079, 46), Some((14, 12)));
        assert_eq!(parse_window_origin(raw, 6079, 0), Some((14, 12)));
        let placement = Placement {
            frame: (14, 12, 560, 736),
            surface: (0, 0),
        };
        assert_eq!(parse_window_placement(raw, 6079, 46), Some(placement));
        assert_eq!(parse_window_placement(raw, 6079, 47), None);
        assert_eq!(parse_window_placement(raw, 6080, 46), None);
        let without_surface = raw.replace("buffer_", "unknown_");
        assert_eq!(parse_window_placement(&without_surface, 6079, 46), None);
    }

    #[test]
    fn marks_minimized_shell_windows_off_screen() {
        let raw = r#"[{"id":47,"pid":6080,"title":"Hidden","x":0,"y":0,"w":100,"h":100,"minimized":true,"visible":false,"stacking":1}]"#;
        let windows = parse_windows(raw, None).expect("valid helper response");
        assert_eq!(windows.len(), 1);
        assert!(!windows[0].is_on_screen);
    }

    #[test]
    fn parses_dbus_owner_and_numeric_identity() {
        assert_eq!(
            parse_quoted_string("(':1.204',)"),
            Some(":1.204".to_owned())
        );
        assert_eq!(parse_first_u32("(uint32 6079,)"), Some(6079));
        assert_eq!(parse_first_u32("(uint32 4,)"), Some(4));
        assert_eq!(parse_first_u32("(6079,)"), Some(6079));
        assert_eq!(parse_quoted_string("(nothing,)"), None);
        assert_eq!(parse_first_u32("(nothing,)"), None);
    }

    /// Scripted bus and procfs answers. Each name or connection maps to a
    /// queue whose last answer repeats, so a test can re-own a name between
    /// the first check and the recheck.
    struct FakeShellBus {
        names: std::cell::RefCell<std::collections::HashMap<&'static str, Vec<&'static str>>>,
        identities: std::cell::RefCell<std::collections::HashMap<&'static str, Vec<(u32, u32)>>>,
        uid: u32,
        trusted_pids: Vec<u32>,
        version: Option<u32>,
        pin_holds: bool,
    }

    fn next_answer<K: std::hash::Hash + Eq, V: Clone>(
        answers: &std::cell::RefCell<std::collections::HashMap<K, Vec<V>>>,
        key: &K,
    ) -> Option<V> {
        let mut answers = answers.borrow_mut();
        let queue = answers.get_mut(key)?;
        if queue.len() > 1 {
            Some(queue.remove(0))
        } else {
            queue.first().cloned()
        }
    }

    impl FakeShellBus {
        /// `:1.97` is the session's Shell (PID 5112). `:1.42` is a second
        /// genuine `gnome-shell` of the same user (PID 4242).
        fn genuine() -> Self {
            Self {
                names: std::cell::RefCell::new(
                    [(DEST, vec![":1.97"]), (COMPOSITOR_DEST, vec![":1.97"])].into(),
                ),
                identities: std::cell::RefCell::new(
                    [(":1.97", vec![(5112, 1000)]), (":1.42", vec![(4242, 1000)])].into(),
                ),
                uid: 1000,
                trusted_pids: vec![5112, 4242],
                version: Some(8),
                pin_holds: true,
            }
        }

        fn with_names(self, helper: Vec<&'static str>, shell: Vec<&'static str>) -> Self {
            *self.names.borrow_mut() = [(DEST, helper), (COMPOSITOR_DEST, shell)].into();
            self
        }
    }

    impl ShellOwnerProbe for FakeShellBus {
        type ProcessPin = u32;

        fn name_owner(&self, name: &str) -> Option<String> {
            let key = [DEST, COMPOSITOR_DEST]
                .into_iter()
                .find(|known| *known == name)?;
            next_answer(&self.names, &key).map(str::to_owned)
        }

        fn connection_identity(&self, owner: &str) -> Option<(u32, u32)> {
            let key = [":1.97", ":1.42"]
                .into_iter()
                .find(|known| *known == owner)?;
            next_answer(&self.identities, &key)
        }

        fn current_uid(&self) -> u32 {
            self.uid
        }

        fn pin_process(&self, pid: u32) -> Option<u32> {
            Some(pid)
        }

        fn process_still_pinned(&self, pid: u32, pin: &u32) -> bool {
            self.pin_holds && pid == *pin
        }

        fn trusted_shell(&self, pid: u32) -> bool {
            self.trusted_pids.contains(&pid)
        }

        fn helper_version(&self, _owner: &str) -> Option<u32> {
            self.version
        }
    }

    #[test]
    fn helper_hosted_by_the_session_shell_is_selected() {
        let bus = FakeShellBus::genuine();
        assert_eq!(select_shell_owner(&bus, None).as_deref(), Some(":1.97"));
        assert_eq!(
            select_shell_owner(&bus, Some(SEMANTIC_CURSOR_API_VERSION)).as_deref(),
            Some(":1.97")
        );
        assert_eq!(
            attest_shell_owner(&bus, true),
            Some((":1.97".to_owned(), Some(8)))
        );
    }

    #[test]
    fn winrects_owner_must_equal_the_gnome_shell_owner() {
        // :1.42 passes every executable check but does not own org.gnome.Shell.
        let decoy = FakeShellBus::genuine().with_names(vec![":1.42"], vec![":1.97"]);
        assert!(decoy.trusted_shell(4242));
        assert_eq!(select_shell_owner(&decoy, None), None);
        let no_shell = FakeShellBus::genuine().with_names(vec![":1.97"], vec![]);
        assert_eq!(select_shell_owner(&no_shell, None), None);
        let no_helper = FakeShellBus::genuine().with_names(vec![], vec![":1.97"]);
        assert_eq!(select_shell_owner(&no_helper, None), None);
        let well_known = FakeShellBus::genuine().with_names(vec![DEST], vec![DEST]);
        assert_eq!(select_shell_owner(&well_known, None), None);
    }

    #[test]
    fn owner_recheck_refuses_reowned_names_and_changed_credentials() {
        let helper_moved =
            FakeShellBus::genuine().with_names(vec![":1.97", ":1.42"], vec![":1.97"]);
        assert_eq!(select_shell_owner(&helper_moved, None), None);
        let shell_moved = FakeShellBus::genuine().with_names(vec![":1.97"], vec![":1.97", ":1.42"]);
        assert_eq!(select_shell_owner(&shell_moved, None), None);
        let recycled = FakeShellBus::genuine();
        recycled
            .identities
            .borrow_mut()
            .insert(":1.97", vec![(5112, 1000), (4242, 1000)]);
        assert_eq!(select_shell_owner(&recycled, None), None);
        let lost_pin = FakeShellBus {
            pin_holds: false,
            ..FakeShellBus::genuine()
        };
        assert_eq!(select_shell_owner(&lost_pin, None), None);
        // The version is read between the checks: a helper that moves after
        // answering cannot lend its version to the attested owner.
        let moved_after_version =
            FakeShellBus::genuine().with_names(vec![":1.97", ":1.42"], vec![":1.97"]);
        assert_eq!(attest_shell_owner(&moved_after_version, true), None);
    }

    #[test]
    fn owner_selection_refuses_wrong_uid_untrusted_process_and_old_api() {
        let other_user = FakeShellBus {
            uid: 1001,
            ..FakeShellBus::genuine()
        };
        assert_eq!(select_shell_owner(&other_user, None), None);
        let untrusted = FakeShellBus {
            trusted_pids: vec![4242],
            ..FakeShellBus::genuine()
        };
        assert_eq!(select_shell_owner(&untrusted, None), None);
        let old_api = FakeShellBus {
            version: Some(7),
            ..FakeShellBus::genuine()
        };
        assert_eq!(select_shell_owner(&old_api, None).as_deref(), Some(":1.97"));
        assert_eq!(
            select_shell_owner(&old_api, Some(SEMANTIC_CURSOR_API_VERSION)),
            None
        );
        let silent_api = FakeShellBus {
            version: None,
            ..FakeShellBus::genuine()
        };
        assert_eq!(
            select_shell_owner(&silent_api, Some(BROWSER_HELPER_API_VERSION)),
            None
        );
        assert_eq!(
            attest_shell_owner(&silent_api, true),
            Some((":1.97".to_owned(), None))
        );
    }

    #[test]
    fn window_capture_needs_a_verified_helper_at_api_9() {
        let with_api = |version| FakeShellBus {
            version,
            ..FakeShellBus::genuine()
        };
        assert_eq!(
            window_capture_owner(&with_api(Some(WINDOW_CAPTURE_API_VERSION))).as_deref(),
            Ok(":1.97")
        );
        assert_eq!(
            window_capture_owner(&with_api(Some(8))),
            Err(WindowCapture::HelperTooOld { api: Some(8) })
        );
        assert_eq!(
            window_capture_owner(&with_api(None)),
            Err(WindowCapture::HelperTooOld { api: None })
        );
        let no_helper = FakeShellBus::genuine().with_names(vec![], vec![":1.97"]);
        assert_eq!(
            window_capture_owner(&no_helper),
            Err(WindowCapture::NoHelper)
        );
        let moved_after_version =
            FakeShellBus::genuine().with_names(vec![":1.97", ":1.42"], vec![":1.97"]);
        assert_eq!(
            window_capture_owner(&moved_after_version),
            Err(WindowCapture::NoHelper)
        );
    }

    #[test]
    fn version_call_leaves_time_for_the_owner_recheck() {
        let now = Instant::now();
        let deadline = now + CAPTURE_CAP;
        let version_deadline = version_call_deadline(now, deadline);
        assert_eq!(version_deadline, now + CAPTURE_CAP / 2);
        assert!(version_deadline < deadline);
        assert_eq!(version_call_deadline(deadline, now), deadline);
    }

    // Two windows of one PID: 363 at x=0 and 438 at x=600, plus another
    // application's focused window 47.
    const SIBLINGS: &str = r#"[{"id":363,"pid":6079,"title":"Main","x":0,"y":0,"w":560,"h":400},{"id":438,"pid":6079,"title":"Dialog","x":600,"y":0,"w":400,"h":300},{"id":47,"pid":6080,"title":"Other","x":1200,"y":0,"w":100,"h":100,"focused":true}]"#;
    const SIBLINGS_REORDERED: &str = r#"[{"id":438,"pid":6079,"title":"Dialog","x":600,"y":0,"w":400,"h":300},{"id":363,"pid":6079,"title":"Main","x":0,"y":0,"w":560,"h":400},{"id":47,"pid":6080,"title":"Other","x":1200,"y":0,"w":100,"h":100,"focused":true}]"#;

    #[test]
    fn exact_window_origin_survives_sibling_stacking_reorder() {
        for raw in [SIBLINGS, SIBLINGS_REORDERED] {
            assert_eq!(parse_window_origin(raw, 6079, 438), Some((600, 0)));
            assert_eq!(parse_window_origin(raw, 6079, 363), Some((0, 0)));
            // A window of another PID, or an unknown ID, has no origin here.
            assert_eq!(parse_window_origin(raw, 6079, 47), None);
            assert_eq!(parse_window_origin(raw, 6079, 999), None);
        }
    }

    #[test]
    fn pid_only_origin_requires_one_owned_window() {
        assert_eq!(parse_window_origin(SIBLINGS, 6079, 0), None);
        assert_eq!(parse_window_origin(SIBLINGS, 6080, 0), Some((1200, 0)));
    }

    #[test]
    fn duplicate_window_identity_is_not_authoritative() {
        let raw = r#"[{"id":438,"pid":6079,"x":0,"y":0,"w":10,"h":10},{"id":438,"pid":6079,"x":600,"y":0,"w":10,"h":10}]"#;
        assert_eq!(parse_window_origin(raw, 6079, 438), None);
    }

    fn shell_window(id: u64, pid: u32, x: i32, focused: bool) -> ShellWindow {
        ShellWindow {
            info: WindowInfo {
                xid: id,
                pid: Some(pid),
                title: format!("window {id}"),
                app_name: String::new(),
                is_on_screen: true,
                z_index: None,
                x,
                y: 0,
                width: 640,
                height: 480,
            },
            focused,
            popup: false,
            surface: None,
        }
    }

    #[test]
    fn activation_targets_the_exact_window_never_a_same_pid_sibling() {
        let siblings = [
            shell_window(363, 6079, 0, false),
            shell_window(438, 6079, 600, false),
            shell_window(47, 6080, 1200, true),
        ];
        let mut reversed = siblings.clone();
        reversed.reverse();
        for windows in [&siblings[..], &reversed[..]] {
            assert_eq!(focused_window(windows).unwrap(), Some((Some(6080), 47)));
        }
        let nothing_focused = [shell_window(438, 6079, 600, false)];
        assert_eq!(focused_window(&nothing_focused).unwrap(), None);
        // A focused ID listed twice cannot name the prior focus to restore.
        let duplicate_focus = [
            shell_window(47, 6080, 0, true),
            shell_window(47, 6080, 1200, false),
        ];
        assert!(focused_window(&duplicate_focus).is_err());
    }

    #[test]
    fn focus_readback_requires_the_exact_window() {
        let sibling_focused = [
            shell_window(363, 6079, 0, true),
            shell_window(438, 6079, 600, false),
        ];
        assert!(!exact_window_focused(&sibling_focused, 438));
        assert!(exact_window_focused(&sibling_focused, 363));
        let target_focused = [
            shell_window(363, 6079, 0, false),
            shell_window(438, 6079, 600, true),
        ];
        assert!(exact_window_focused(&target_focused, 438));
        assert!(!exact_window_focused(&target_focused, 999));
        let duplicate = [
            shell_window(438, 6079, 0, true),
            shell_window(438, 6079, 600, true),
        ];
        assert!(!exact_window_focused(&duplicate, 438));
    }

    #[test]
    fn accessibility_fallback_handles_are_not_shell_sequences() {
        // The AT-SPI window list hands out `pid << 16 | ordinal`.
        let handle = 3_592_163u64 << 16;
        assert_eq!(shell_sequence_id(handle), None);
        assert!(!activate_window(handle));
        let deadline = Instant::now() + Duration::from_secs(1);
        assert!(trusted_focus_window(3_592_163, handle, deadline).is_err());
        assert_eq!(shell_sequence_id(u64::from(u32::MAX)), Some(u32::MAX));
        assert_eq!(shell_sequence_id(33), Some(33));
    }

    #[test]
    fn an_open_menu_is_not_another_window_of_its_app() {
        // GetRects on GNOME 46 while a GTK3 menu bar menu is open. Every id is
        // listed, for focus checks; only the window itself is a top-level.
        let raw = r#"[{"id":21,"pid":275,"title":"CuaTestHarness GTK3","x":118,"y":128,"w":560,"h":757,"popup":false},{"id":22,"pid":275,"title":"","x":130,"y":203,"w":146,"h":26,"popup":true}]"#;
        let windows = parse_shell_windows(raw, Some(275)).expect("valid helper response");
        assert_eq!(windows.len(), 2);
        assert_eq!(top_level_ids(&windows), [21]);

        // A helper before API 14 doesn't mark popups, so nothing is left out.
        let old = parse_shell_windows(&raw.replace(r#","popup":true"#, ""), Some(275)).unwrap();
        assert_eq!(top_level_ids(&old), [21, 22]);
    }

    #[cfg(feature = "portal-input")]
    #[test]
    fn the_shell_reports_the_keyboard_or_nothing() {
        let locks = |caps, modifier_held| LockKeys {
            caps,
            num: false,
            modifier_held,
        };
        assert_eq!(
            parse_keyboard(r#"{"layout":1,"caps":true,"num":false,"modifier_held":false}"#),
            Some((Some(1), locks(true, false)))
        );
        // The Shell can't vouch for the layout, but still knows the locks.
        assert_eq!(
            parse_keyboard(r#"{"layout":null,"caps":false,"num":false,"modifier_held":true}"#),
            Some((None, locks(false, true)))
        );
        assert_eq!(parse_keyboard(r#"{"layout":0}"#), None);
    }

    #[test]
    fn preserves_exact_focus_from_shell_snapshot() {
        let raw = r#"[{"id":46,"pid":6079,"title":"Target","x":66,"y":32,"w":958,"h":736,"focused":false,"minimized":false,"visible":true,"stacking":2},{"id":47,"pid":6080,"title":"Sentinel","x":0,"y":0,"w":100,"h":100,"focused":true,"minimized":false,"visible":true,"stacking":3}]"#;
        let windows = parse_shell_windows(raw, None).expect("valid helper response");
        assert_eq!(windows.len(), 2);
        assert!(!windows[0].focused);
        assert!(windows[1].focused);
        assert_eq!(windows[1].info.xid, 47);
    }

    #[test]
    fn window_frame_checks_helper_support_before_narrowing_the_id() {
        let with_api = |version| FakeShellBus {
            version,
            ..FakeShellBus::genuine()
        };
        assert_eq!(
            resolve_frame_owner_and_id(&with_api(Some(MOVE_RESIZE_API_VERSION)), 438),
            Ok((":1.97".into(), 438))
        );
        let wide_id = u64::from(u32::MAX) + 1;
        let no_helper = FakeShellBus::genuine().with_names(vec![], vec![":1.97"]);
        assert_eq!(
            resolve_frame_owner_and_id(&no_helper, wide_id),
            Err(WindowFrameFailure::HelperUnavailable)
        );
        assert_eq!(
            resolve_frame_owner_and_id(&with_api(Some(14)), wide_id),
            Err(WindowFrameFailure::HelperTooOld { api: Some(14) })
        );
        assert_eq!(
            resolve_frame_owner_and_id(&with_api(None), wide_id),
            Err(WindowFrameFailure::HelperTooOld { api: None })
        );
        assert_eq!(
            resolve_frame_owner_and_id(&with_api(Some(15)), wide_id),
            Err(WindowFrameFailure::WindowNotFound)
        );
    }

    #[test]
    fn window_frame_returns_geometry_only_for_the_verified_top_level() {
        let windows = parse_shell_windows(SIBLINGS, None).unwrap();
        assert_eq!(
            verify_frame_target_owner(&windows, 438, 6079),
            Ok([600.0, 0.0, 400.0, 300.0])
        );
        assert_eq!(
            verify_frame_target_owner(&windows, 47, 6079),
            Err(WindowFrameFailure::WindowPidMismatch {
                actual: Some(6080),
                detail: None,
            })
        );
        assert_eq!(
            verify_frame_target_owner(&windows, 999, 6079),
            Err(WindowFrameFailure::WindowNotFound)
        );
        let popup_raw = r#"[{"id":21,"pid":275,"title":"Main","x":0,"y":0,"w":640,"h":480,"popup":false},{"id":22,"pid":275,"title":"","x":10,"y":20,"w":140,"h":26,"popup":true}]"#;
        let with_popup = parse_shell_windows(popup_raw, None).unwrap();
        assert_eq!(
            verify_frame_target_owner(&with_popup, 21, 275),
            Ok([0.0, 0.0, 640.0, 480.0])
        );
        assert_eq!(
            verify_frame_target_owner(&with_popup, 22, 275),
            Err(WindowFrameFailure::FrameNotSettable {
                reason: "frame_not_settable",
                detail: "popup window cannot be moved or resized".into(),
            })
        );
    }

    #[test]
    fn move_resize_maps_explicit_success_and_refusals() {
        assert_eq!(
            parse_move_resize_reply(r#"{"ok":true,"id":438,"x":-120,"y":-40,"w":760,"h":560}"#),
            Ok(())
        );
        assert_eq!(
            parse_move_resize_reply(
                r#"{"ok":false,"error":"owner_mismatch","actual_pid":6080,"message":"Window 47 belongs to pid 6080, not pid 6079"}"#
            ),
            Err(WindowFrameFailure::WindowPidMismatch {
                actual: Some(6080),
                detail: Some("Window 47 belongs to pid 6080, not pid 6079".into()),
            })
        );
        assert_eq!(
            parse_move_resize_reply(
                r#"{"ok":false,"error":"owner_mismatch","message":"owner mismatch"}"#
            ),
            Err(WindowFrameFailure::WindowPidMismatch {
                actual: None,
                detail: Some("owner mismatch".into()),
            })
        );
        assert_eq!(
            parse_move_resize_reply(
                r#"{"ok":false,"error":"fullscreen","message":"Fullscreen window cannot be moved or resized"}"#
            ),
            Err(WindowFrameFailure::FrameNotSettable {
                reason: "window_fullscreen",
                detail: "Fullscreen window cannot be moved or resized".into(),
            })
        );
        assert_eq!(
            parse_move_resize_reply(
                r#"{"ok":false,"error":"maximized","message":"Maximized window cannot be moved or resized; restore it first"}"#
            ),
            Err(WindowFrameFailure::FrameNotSettable {
                reason: "window_maximized",
                detail: "Maximized window cannot be moved or resized; restore it first".into(),
            })
        );
        assert_eq!(
            parse_move_resize_reply(
                r#"{"ok":false,"error":"not_movable","message":"Window does not allow moving"}"#
            ),
            Err(WindowFrameFailure::FrameNotSettable {
                reason: "frame_not_settable",
                detail: "Window does not allow moving".into(),
            })
        );
        assert_eq!(
            parse_move_resize_reply(
                r#"{"ok":false,"error":"not_resizable","message":"Window does not allow resizing"}"#
            ),
            Err(WindowFrameFailure::FrameNotSettable {
                reason: "frame_not_settable",
                detail: "Window does not allow resizing".into(),
            })
        );
        assert_eq!(
            parse_move_resize_reply(
                r#"{"ok":false,"error":"minimized","message":"Minimized window cannot be moved or resized"}"#
            ),
            Err(WindowFrameFailure::WindowMinimized(
                "Minimized window cannot be moved or resized".into()
            ))
        );
        assert_eq!(
            parse_move_resize_reply(
                r#"{"ok":false,"error":"window_not_found","message":"Window 999 is not mapped"}"#
            ),
            Err(WindowFrameFailure::WindowNotFound)
        );
        assert_eq!(
            parse_move_resize_reply(
                r#"{"ok":false,"error":"invalid_size","message":"Window coordinates must be integers and width and height must be positive integers"}"#
            ),
            Err(WindowFrameFailure::InvalidArguments(
                "Window coordinates must be integers and width and height must be positive integers"
                    .into()
            ))
        );
        assert_eq!(
            parse_move_resize_reply(r#"{"ok":false,"error":"unexpected"}"#),
            Err(WindowFrameFailure::Failed("unexpected".into()))
        );
    }

    #[test]
    fn move_resize_without_a_boolean_status_has_an_uncertain_effect() {
        for raw in [
            "not json",
            "{}",
            r#"{"error":"minimized"}"#,
            r#"{"ok":"false","error":"minimized"}"#,
        ] {
            assert!(
                matches!(
                    parse_move_resize_reply(raw),
                    Err(WindowFrameFailure::Uncertain(_))
                ),
                "{raw}"
            );
        }
    }

    #[test]
    fn bundled_helper_uses_host_owned_modifier_badge_chips() {
        assert!(EXTENSION_SOURCE.contains("GetVersion()"));
        // v14 adds GetKeyboard() and marks popups in GetRects(); v15 adds MoveResize().
        assert_eq!(KEYBOARD_API_VERSION, 14);
        assert_eq!(MOVE_RESIZE_API_VERSION, 15);
        assert!(EXTENSION_SOURCE.contains("return 15;"));
        assert!(EXTENSION_SOURCE.contains("<method name=\"GetKeyboard\">"));
        assert!(EXTENSION_SOURCE.contains("<method name=\"Move\">"));
        assert!(EXTENSION_SOURCE.contains("<method name=\"MoveResize\">"));
        assert!(EXTENSION_SOURCE.contains("PlayCursorPath(trackJson)"));
        assert!(EXTENSION_SOURCE.contains("SetCursorLook(lookJson)"));
        assert!(EXTENSION_SOURCE.contains("function drawCursorHalo"));
        assert_eq!(POSE_CURSOR_API_VERSION, 11);
        assert!(EXTENSION_SOURCE.contains("SetCursorState"));
        assert!(EXTENSION_SOURCE.contains("SetCursorColor"));
        assert!(EXTENSION_SOURCE.contains("SetSessionLabel"));
        assert!(EXTENSION_SOURCE.contains("const DISPLAY_SIZE = 42;"));
        assert!(EXTENSION_SOURCE.contains("const GLOW_PADDING = 24;"));
        assert!(EXTENSION_SOURCE.contains("function drawCursorGlowShape"));
        assert!(EXTENSION_SOURCE.contains("function glowPath"));
        // The helper draws no action marks.
        assert!(!EXTENSION_SOURCE.contains("function drawActionCue"));
        assert!(EXTENSION_SOURCE.contains("width + 1.5"));
        assert!(EXTENSION_SOURCE.contains("width - 1"));
        assert!(EXTENSION_SOURCE.contains("createGlowSurface(this._fillColor)"));
        assert!(EXTENSION_SOURCE.contains("cr.translate(-GLOW_PADDING, -GLOW_PADDING);"));
        assert!(EXTENSION_SOURCE.contains("function drawBadgeChip"));
        assert!(EXTENSION_SOURCE.contains("function badgeStyle(fillColor)"));
        assert!(EXTENSION_SOURCE.contains("this._badge.add_child(this._badgeLabel)"));
        assert!(EXTENSION_SOURCE.contains("this._deliveryChip"));
        assert!(EXTENSION_SOURCE.contains("this._targetChip"));
        assert!(EXTENSION_SOURCE.contains("if (labelAlpha > 0.001 || chipAlpha > 0.001)"));
        assert!(EXTENSION_SOURCE.contains("this._badgeLabel.hide()"));
        assert!(!EXTENSION_SOURCE.contains("this._badgeIdentity"));
        assert!(!EXTENSION_SOURCE.contains("this._badgeDot"));
        assert!(!EXTENSION_SOURCE.contains("function drawModifiers"));
        let metadata: serde_json::Value =
            serde_json::from_str(EXTENSION_METADATA).expect("valid bundled helper metadata");
        assert_eq!(metadata["version"], MOVE_RESIZE_API_VERSION);

        for action in [
            "idle", "observe", "click", "drag", "scroll", "text", "key", "navigate", "app",
            "transfer", "record", "system",
        ] {
            assert!(
                EXTENSION_SOURCE.contains(&format!("'{action}'")),
                "missing semantic cursor state {action}"
            );
        }

        assert!(!EXTENSION_SOURCE.contains("const VERTS"));
        assert!(!EXTENSION_SOURCE.contains("setSourceRGBA(0.10, 0.75, 1.00"));
    }
}
