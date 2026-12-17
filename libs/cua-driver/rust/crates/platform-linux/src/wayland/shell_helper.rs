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
//! - `SetCursorState(...)` / `SetCursorColor(...)` — keep the compositor cursor
//!   aligned with the shared semantic theme and active session identity.
//! - `PlayCursorPath(json)` / `SetCursorLook(json)` (API 11) — play the shared
//!   planner's poses (path, float, rotation) and paint the shared halo
//!   (`cursor_overlay::pose_stream`).
//! - `CaptureWindow(id,pid)` (API 9) / `CaptureWindowPreview(id,pid,max)`
//!   (API 10) — snapshot one window's own actor, so a covering window never
//!   shows; the preview variant downscales on the GPU first.
//!
//! Everything here is **best-effort**: if the extension isn't installed/enabled
//! the calls return `None` / no-op and callers keep the prior behaviour (no
//! screen coords, no Wayland cursor). Reuses one session-bus connection on a
//! dedicated runtime; preview frames do not spawn subprocesses or poll for exit.

use std::os::unix::fs::MetadataExt;
mod transport;
use std::time::{Duration, Instant};

use crate::interaction::operation_deadline;
use crate::x11::WindowInfo;

const FOCUS_CONFIRM: Duration = Duration::from_millis(500);
const CALL_CAP: Duration = Duration::from_millis(800);
const CAPTURE_CAP: Duration = Duration::from_secs(5);

const DEST: &str = "org.cua.WinRects";
const COMPOSITOR_DEST: &str = "org.gnome.Shell";
/// The running Shell exports `org.gnome.Shell.Extensions` on
/// `SHELL_OBJECT_PATH` with a read-only `ShellVersion` property: the Shell's
/// own `Config.PACKAGE_VERSION`, i.e. the version actually running — the same
/// value `extension.js` gates capture on. The well-known name
/// `org.gnome.Shell.Extensions` has no owner, so reads go to the attested
/// unique owner of `COMPOSITOR_DEST` instead.
const SHELL_OBJECT_PATH: &str = "/org/gnome/Shell";
const SHELL_EXTENSIONS_IFACE: &str = "org.gnome.Shell.Extensions";
const SHELL_VERSION_PROPERTY: &str = "ShellVersion";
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
/// `SetCursorLook(json)` / `PlayCursorPath(json)`: the helper plays the
/// shared planner's poses (float, rotation) and paints the shared halo.
pub const POSE_CURSOR_API_VERSION: u32 = 11;

#[derive(Debug, Clone)]
struct ShellWindow {
    info: WindowInfo,
    focused: bool,
}

pub fn available() -> bool {
    shell_owner(false, operation_deadline(CALL_CAP)).is_some()
}

/// The running GNOME Shell's major version, read from the attested Shell's
/// own session-bus connection — the same connection that hosts the helper.
/// This is the version running now (`Config.PACKAGE_VERSION`, the value
/// `extension.js` gates capture on), not a `gnome-shell --version` from PATH
/// that a package update before the next logout can already have moved on.
///
/// The read goes to the attested unique owner of `COMPOSITOR_DEST` at
/// `SHELL_OBJECT_PATH`, because the well-known name
/// `org.gnome.Shell.Extensions` has no owner. `None` when the helper is not
/// attested or the property cannot be read; callers then keep their tier
/// cascade, and the helper still refuses capture at 50+ at capture time.
pub fn running_shell_major_version() -> Option<u32> {
    let deadline = operation_deadline(CALL_CAP);
    let owner = shell_owner(false, deadline)?;
    let raw = transport::get_property(
        &owner,
        SHELL_OBJECT_PATH,
        SHELL_EXTENSIONS_IFACE,
        SHELL_VERSION_PROPERTY,
        deadline,
    )?;
    parse_shell_version_major(&raw)
}

/// The major of a `ShellVersion` string like `"50.1"`. Anything that is
/// not a numeric major fails closed to `None`.
fn parse_shell_version_major(raw: &str) -> Option<u32> {
    let major = raw.split('.').next()?.trim();
    major.parse().ok()
}

/// Whether GNOME Shell is this session's compositor: the desktop name says
/// so, or `org.gnome.Shell` has an owner on the session bus. The bus check
/// keeps a daemon started without `XDG_CURRENT_DESKTOP` from treating GNOME
/// as a compositor with no Shell at all.
pub fn gnome_shell_session() -> bool {
    std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|desktops| {
        desktops
            .split(':')
            .any(|desktop| desktop.eq_ignore_ascii_case("gnome"))
    }) || SessionShellProbe {
        deadline: operation_deadline(CALL_CAP),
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

fn parse_quoted_string(raw: &str) -> Option<String> {
    let start = raw.find('\'')? + 1;
    let end = raw[start..].find('\'')? + start;
    (end > start).then(|| raw[start..end].to_owned())
}

fn parse_first_u32(raw: &str) -> Option<u32> {
    // `gdbus call` renders typed scalars as `(uint32 6079,)`. Searching the
    // whole string would incorrectly return the `32` in the type annotation.
    let payload = raw.split_once("uint32").map_or(raw, |(_, payload)| payload);
    payload
        .split(|character: char| !character.is_ascii_digit())
        .find(|part| !part.is_empty())?
        .parse()
        .ok()
}

fn current_uid() -> u32 {
    std::fs::metadata("/proc/self")
        .map(|meta| meta.uid())
        .unwrap_or(u32::MAX)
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
    Png(Vec<u8>),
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
        .map_or(WindowCapture::Unavailable, WindowCapture::Png)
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
fn to_logical_frame(png: Vec<u8>, frame: (u32, u32)) -> Option<Vec<u8>> {
    let pixels = crate::capture::png_dimensions_pub(&png).ok()?;
    if pixels == frame {
        return Some(png);
    }
    if !uniformly_scaled(pixels, frame) {
        return None;
    }
    let image = image::load_from_memory_with_format(&png, image::ImageFormat::Png).ok()?;
    let mut out = std::io::Cursor::new(Vec::new());
    image
        .resize_exact(frame.0, frame.1, image::imageops::FilterType::Lanczos3)
        .write_to(&mut out, image::ImageFormat::Png)
        .ok()?;
    Some(out.into_inner())
}

/// Preview-sized pixels of one window, downscaled in the compositor, plus the
/// window's logical frame size. `None` when the helper is older than API 10
/// or refuses; callers then take the full-size capture path.
pub fn screenshot_window_preview(
    id: u64,
    pid: u32,
    max_dimension: u32,
) -> Option<(Vec<u8>, u32, u32)> {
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
    let png = strip_preview_timestamp(decode_capture(&raw)?)?;
    // The helper reports the frame at the actor's resource scale.
    let backing = parse_preview_dimensions(&raw)?;
    if !uniformly_scaled(backing, frame) || frame_size(&owner, id, Some(pid), deadline)? != frame {
        return None;
    }
    // A capture under the cap is not downscaled, so it is still the backing size.
    let pixels = crate::capture::png_dimensions_pub(&png).ok()?;
    let png = if pixels.0 > frame.0 || pixels.1 > frame.1 {
        to_logical_frame(png, frame)?
    } else {
        png
    };
    Some((png, frame.0, frame.1))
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

/// GNOME embeds a wall-clock `Creation Time` text chunk even when the pixels
/// are identical. Remove only that chunk, so a host can drop unchanged
/// preview frames by comparing bytes, without decoding pixels.
fn strip_preview_timestamp(mut png: Vec<u8>) -> Option<Vec<u8>> {
    if !png.starts_with(b"\x89PNG\r\n\x1a\n") {
        return None;
    }
    let mut offset = 8usize;
    loop {
        let header = png.get(offset..offset.checked_add(8)?)?;
        let size = u32::from_be_bytes(header[..4].try_into().ok()?) as usize;
        let end = offset.checked_add(12)?.checked_add(size)?;
        let chunk = png.get(offset..end)?;
        if &chunk[4..8] == b"tEXt" && chunk[8..8 + size].starts_with(b"Creation Time\0") {
            png.drain(offset..end);
        } else if &chunk[4..8] == b"IEND" {
            return (size == 0 && end == png.len()).then_some(png);
        } else {
            offset = end;
        }
    }
}

/// Capture the GNOME stage through the compositor helper.
///
/// Mutter does not expose wlroots screencopy protocols, and its one-shot
/// Screenshot portal may reject an unregistered command-line process. The
/// opt-in helper already runs inside Shell for geometry and activation, so it
/// can use Shell's screenshot API without confusing a stable Wayland window id
/// for an X11 drawable.
pub fn screenshot_display() -> Option<Vec<u8>> {
    let raw = gdbus_call("Capture", &[], operation_deadline(CAPTURE_CAP))?;
    decode_capture(&raw)
}

/// Capture the GNOME stage only when the helper owner and current browser API
/// have passed the same compositor-attestation checks used for mutation.
pub fn trusted_screenshot_display() -> Option<Vec<u8>> {
    let raw = trusted_gdbus_call("Capture", &[], operation_deadline(CAPTURE_CAP))?;
    decode_capture(&raw)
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
/// `WindowRoute::OutputCrop` crops the Shell stage to this same frame
/// rectangle, and GTK's AT-SPI `CoordType::Window` coordinates are relative to
/// that frame. Using Mutter's larger surface-buffer rectangle here shifts
/// elements up and left by the client-side shadow extents whenever the window
/// is floating, so pixel actions derived from the returned screenshot miss
/// their target.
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

/// The one window matching `window_id`, or the only window when no ID is
/// given. A duplicated ID is not authoritative.
fn select_window(windows: Vec<WindowInfo>, window_id: Option<u64>) -> Option<WindowInfo> {
    let mut matches = windows
        .into_iter()
        .filter(|window| window_id.is_none_or(|wanted| window.xid == wanted));
    let window = matches.next()?;
    matches.next().is_none().then_some(window)
}

/// Enumerate GNOME Shell toplevels when the compositor helper is available.
///
/// AT-SPI remains the source of accessibility elements, but it is a poor
/// source of truth for desktop window discovery: one unresponsive application
/// can exhaust the bounded registry walk and hide every healthy toplevel. The
/// shell already owns the authoritative stacking list, geometry, visibility,
/// title, and PID, so use that metadata directly for `list_windows`.
pub fn list_windows(filter_pid: Option<u32>) -> Option<Vec<WindowInfo>> {
    let raw = gdbus_call("GetRects", &[], operation_deadline(CALL_CAP))?;
    parse_windows(&raw, filter_pid)
}

/// Return one compositor-attested GNOME window only when the current helper
/// API is hosted by the verified Shell owner.
pub fn trusted_window_for_id(pid: u32, window_id: u64) -> Option<WindowInfo> {
    shell_sequence_id(window_id)?;
    exact_shell_window(
        &trusted_shell_windows(Some(pid), operation_deadline(CALL_CAP))?,
        pid,
        window_id,
    )
    .map(|window| window.info.clone())
}

/// Whether every helper capture entry point fails closed on the running
/// session: an attested helper on GNOME Shell 50 or newer, where the
/// extension refuses `Capture`, `CaptureWindow`, and `CaptureWindowPreview`
/// before any offscreen render (Mutter #5278; cua #3985, #5416).
///
/// `false` when no helper is attested — the version read then answers
/// `None` and the caller keeps its existing cascade — and on GNOME
/// 45-49, where helper capture works and stays first. An attested helper
/// whose Shell version cannot be read also answers `false`: the caller
/// tries helper capture exactly as before, and the helper itself still
/// refuses at capture time on 50+.
pub fn capture_refused_session() -> bool {
    running_shell_major_version().is_some_and(|version| version >= 50)
}

/// The attested `GetRects` record for `window_id` plus whether that
/// record is the topmost window of the same snapshot.
///
/// The snapshot is always the helper's FULL unfiltered stacking list:
/// every listed window — including windows whose pid Mutter reports as
/// unknown — participates in the topmost proof. `pid`, when the caller
/// supplied one, only binds the matched target to that process; a
/// pid-unknown window can never be a pid-bound target. `None` matches
/// on the stable id alone. A duplicated id is never authoritative and
/// answers `None`, like [`trusted_window_for_id`].
///
/// The topmost proof comes from the same snapshot as the geometry, so
/// the two cannot disagree: under the shared stacking contract (a
/// higher `z_index` is closer to the front) the target must carry the
/// strictly highest stacking index of every listed window, and every
/// listed window must report one. A minimized or off-screen target is
/// never frontmost.
pub fn attested_topmost_window(window_id: u64, pid: Option<u32>) -> Option<(WindowInfo, bool)> {
    shell_sequence_id(window_id)?;
    // The topmost proof must run against the FULL stacking snapshot. A
    // pid-filtered list contains only the target application's own windows,
    // so a covering window from another application would be invisible and
    // the target would be vacuously "topmost" (the wiring bug H-090's live
    // verification caught). Filter nothing here; the pid check in
    // [`attested_topmost_proof`] still binds the target to its process.
    let windows = trusted_shell_windows(None, operation_deadline(CALL_CAP))?;
    attested_topmost_proof(&windows, window_id, pid)
}

/// The pure identity + topmost proof of [`attested_topmost_window`] over an
/// already-read stacking snapshot, so the wiring is hermetically testable.
/// `windows` must be the helper's unfiltered `GetRects` snapshot: the
/// frontmost verdict is only meaningful against every listed window.
fn attested_topmost_proof(
    windows: &[ShellWindow],
    window_id: u64,
    pid: Option<u32>,
) -> Option<(WindowInfo, bool)> {
    let mut matched = windows.iter().filter(|window| window.info.xid == window_id);
    let target = matched.next()?;
    if matched.next().is_some() {
        return None; // A duplicated id is not authoritative.
    }
    if pid.is_some_and(|pid| target.info.pid != Some(pid)) {
        return None;
    }
    let frontmost = target.info.is_on_screen && is_topmost(&target.info, windows);
    Some((target.info.clone(), frontmost))
}

/// Whether `target` is the topmost window of `windows` under the shared
/// stacking contract: a higher `z_index` is closer to the front, so the
/// target must carry a reported stacking index strictly higher than
/// every other listed window, and every other window must report one.
/// Array position is never stacking evidence.
fn is_topmost(target: &WindowInfo, windows: &[ShellWindow]) -> bool {
    let Some(z_index) = target.z_index else {
        return false;
    };
    windows
        .iter()
        .filter(|window| window.info.xid != target.xid)
        .all(|window| window.info.z_index.is_some_and(|other| z_index > other))
}

/// The one Shell window with this PID and stable sequence ID. A same-PID
/// sibling never substitutes, and a duplicated ID is not authoritative.
fn exact_shell_window(windows: &[ShellWindow], pid: u32, window_id: u64) -> Option<&ShellWindow> {
    let mut matches = windows
        .iter()
        .filter(|window| window.info.pid == Some(pid) && window.info.xid == window_id);
    let window = matches.next()?;
    matches.next().is_none().then_some(window)
}

/// Shell stable sequences are u32. Wider values, such as the AT-SPI fallback
/// handles (`pid << 16`), are never passed to `Activate`.
fn shell_sequence_id(window_id: u64) -> Option<u32> {
    u32::try_from(window_id).ok()
}

/// Fresh focus readback for one exact window ID.
fn exact_window_focused(windows: &[ShellWindow], window_id: u32) -> bool {
    let mut matches = windows
        .iter()
        .filter(|window| window.info.xid == u64::from(window_id));
    matches.next().is_some_and(|window| window.focused) && matches.next().is_none()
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
    crate::interaction::confirm(deadline, |deadline| Ok::<_, ()>(focused(deadline)))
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
        && focus_confirmed(deadline, |deadline| {
            let observed = match trusted_focus(deadline) {
                Ok(focused) => crate::interaction::facts::Fact::Known(focused),
                Err(error) => crate::interaction::facts::Fact::Unknown(error.to_string()),
            };
            crate::interaction::policy::focused(&(Some(pid), window_id), &observed)
        });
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

    Some(
        windows
            .into_iter()
            .filter_map(|window| {
                // Mutter reports pid -1 for toplevels whose owner cannot be
                // resolved (notably Xwayland clients without _NET_WM_PID).
                // Keep such windows in the snapshot with pid None: they can
                // never be a pid-bound target, but they must still take part
                // in the stacking comparison, or a topmost proof could be
                // defeated by an ownerless window stacked above the target.
                let pid = window
                    .get("pid")
                    .and_then(|value| u32::try_from(value.as_u64()?).ok());
                if filter_pid.is_some_and(|wanted| Some(wanted) != pid) {
                    return None;
                }
                let id = window.get("id")?.as_u64()?.max(1);
                let x = i32::try_from(window.get("x")?.as_i64()?).ok()?;
                let y = i32::try_from(window.get("y")?.as_i64()?).ok()?;
                let width = u32::try_from(window.get("w")?.as_u64()?).ok()?;
                let height = u32::try_from(window.get("h")?.as_u64()?).ok()?;
                let visible = window
                    .get("visible")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(width > 0 && height > 0);
                let minimized = window
                    .get("minimized")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                let title = window
                    .get("title")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let z_index = window
                    .get("stacking")
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|value| usize::try_from(value).ok());

                Some(ShellWindow {
                    info: WindowInfo {
                        xid: id,
                        pid,
                        app_name: title.clone(),
                        title,
                        is_on_screen: visible && !minimized && width > 0 && height > 0,
                        z_index,
                        x,
                        y,
                        width,
                        height,
                    },
                    focused: window
                        .get("focused")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false),
                })
            })
            .collect(),
    )
}

/// Glide the agent cursor to screen `(x, y)`.
pub fn move_cursor(x: i32, y: i32) {
    let _ = gdbus_call(
        "MoveCursor",
        &[x.to_string(), y.to_string()],
        operation_deadline(CALL_CAP),
    );
}

/// Snap + pulse the agent cursor at screen `(x, y)` (a click indicator).
pub fn click_pulse(x: i32, y: i32) {
    let _ = gdbus_call(
        "ClickPulse",
        &[x.to_string(), y.to_string()],
        operation_deadline(CALL_CAP),
    );
}

/// Set the stable session-specific fill color for the compositor cursor.
pub fn set_cursor_color(fill_color: &str) {
    let _ = gdbus_call(
        "SetCursorColor",
        &[fill_color.to_owned()],
        operation_deadline(CALL_CAP),
    );
}

/// Update the compositor-owned cursor's semantic action state.
///
/// Callers gate this method on helper v8 so an older helper cannot silently
/// render the retired cursor artwork.
pub fn set_cursor_state(action: &str, delivery: &str, target: &str, active: bool) {
    let _ = gdbus_call(
        "SetCursorState",
        &[
            action.to_owned(),
            delivery.to_owned(),
            target.to_owned(),
            active.to_string(),
        ],
        operation_deadline(CALL_CAP),
    );
}

/// Set the resting float and halo the compositor cursor paints
/// ([`cursor_overlay::pose_stream::PoseLook::to_json`]). Helper API 11.
pub fn set_cursor_look(look_json: &str) {
    let _ = gdbus_call(
        "SetCursorLook",
        &[look_json.to_owned()],
        operation_deadline(CALL_CAP),
    );
}

/// Play a planned move on the compositor cursor
/// ([`cursor_overlay::pose_stream::PoseTrack::to_json`]). Helper API 11.
pub fn play_cursor_path(track_json: &str) {
    let _ = gdbus_call(
        "PlayCursorPath",
        &[track_json.to_owned()],
        operation_deadline(CALL_CAP),
    );
}

/// Set the renderer-visible public session label for the compositor cursor.
pub fn set_session_label(label: &str) {
    let _ = gdbus_call(
        "SetSessionLabel",
        &[label.to_owned()],
        operation_deadline(CALL_CAP),
    );
}

/// Hide the agent cursor.
pub fn hide_cursor() {
    let _ = gdbus_call("HideCursor", &[], operation_deadline(CALL_CAP));
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let stable = strip_preview_timestamp(first.clone()).unwrap();
        assert_eq!(stable, strip_preview_timestamp(second).unwrap());
        assert_eq!(
            image::load_from_memory(&stable).unwrap().to_rgba8(),
            image::load_from_memory(&first).unwrap().to_rgba8()
        );
        assert!(stable.windows(8).any(|bytes| bytes == b"Software"));
        assert_eq!(Some(stable.clone()), strip_preview_timestamp(stable));
        assert!(strip_preview_timestamp(first[..first.len() - 1].to_vec()).is_none());
        let mut malformed = first;
        malformed[8..12].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(strip_preview_timestamp(malformed).is_none());
    }

    fn solid_png(width: u32, height: u32) -> Vec<u8> {
        let image = image::RgbaImage::from_pixel(width, height, image::Rgba([255, 0, 0, 255]));
        let mut out = std::io::Cursor::new(Vec::new());
        image.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    fn stacking_window(xid: u64, z_index: Option<usize>) -> ShellWindow {
        ShellWindow {
            info: WindowInfo {
                xid,
                pid: Some(4242),
                app_name: "test".to_owned(),
                title: "Test window".to_owned(),
                is_on_screen: true,
                z_index,
                x: 0,
                y: 0,
                width: 100,
                height: 100,
            },
            focused: false,
        }
    }

    #[test]
    fn the_topmost_window_of_a_snapshot_is_the_highest_stacking_index() {
        // The helper's stacking contract: a higher z_index is closer to
        // the front, so the target must carry the strictly highest index.
        let windows = vec![
            stacking_window(1, Some(0)),
            stacking_window(2, Some(2)),
            stacking_window(3, Some(1)),
        ];
        assert!(is_topmost(&windows[1].info, &windows));
        assert!(!is_topmost(&windows[0].info, &windows));
        assert!(!is_topmost(&windows[2].info, &windows));
    }

    #[test]
    fn a_missing_stacking_index_never_proves_a_window_frontmost() {
        // The target itself reports no stacking index.
        let windows = vec![stacking_window(1, Some(0)), stacking_window(2, None)];
        assert!(!is_topmost(&windows[1].info, &windows));
        // Another listed window reports no stacking index, so "strictly
        // higher than every listed window" cannot be proven.
        let windows = vec![stacking_window(1, None), stacking_window(2, Some(0))];
        assert!(!is_topmost(&windows[1].info, &windows));
    }

    #[test]
    fn a_tied_stacking_index_never_proves_a_window_frontmost() {
        // Two windows share the top reported index: the snapshot cannot
        // break the tie, so neither can be proven frontmost.
        let windows = vec![stacking_window(1, Some(3)), stacking_window(2, Some(3))];
        assert!(!is_topmost(&windows[0].info, &windows));
        assert!(!is_topmost(&windows[1].info, &windows));
    }

    #[test]
    fn a_covering_window_from_another_process_defeats_the_frontmost_proof() {
        // The wiring bug H-090's live verification caught: a pid-filtered
        // snapshot contains only the target application's own windows, so a
        // covering window from another process was invisible and the target
        // came back vacuously frontmost. The proof must see the FULL
        // unfiltered stacking snapshot.
        let mut coverer = stacking_window(10, Some(4));
        coverer.info.pid = Some(9999); // another application, stacked above
        let covered = stacking_window(40, Some(3));
        let windows = vec![covered.clone(), coverer.clone()];
        let (_, frontmost) = attested_topmost_proof(&windows, 40, Some(4242)).unwrap();
        assert!(
            !frontmost,
            "a window with a higher-stacking sibling from another process is not frontmost"
        );

        // Same snapshot shape with the target raised above the coverer:
        // the identical proof now passes, so the verdict tracks stacking.
        let mut raised = covered;
        raised.info.z_index = Some(5);
        let windows = vec![raised, coverer];
        let (_, frontmost) = attested_topmost_proof(&windows, 40, Some(4242)).unwrap();
        assert!(frontmost);
    }

    #[test]
    fn a_window_with_an_unknown_pid_still_defeats_the_frontmost_proof() {
        // Mutter reports pid -1 for toplevels whose owner cannot be
        // resolved (notably Xwayland clients without _NET_WM_PID). The
        // parser keeps them with pid None so the stacking comparison sees
        // them; an ownerless window stacked above the target must defeat
        // the topmost proof instead of vanishing from the snapshot.
        let raw = r#"[
            {"id":40,"pid":4242,"title":"Target","x":10,"y":10,"w":640,"h":480,"visible":true,"minimized":false,"stacking":3},
            {"id":41,"pid":-1,"title":"Ownerless","x":0,"y":0,"w":800,"h":600,"visible":true,"minimized":false,"stacking":5},
            {"id":42,"title":"No pid field","x":0,"y":0,"w":100,"h":100,"visible":true,"minimized":false,"stacking":1}
        ]"#;
        let windows = parse_shell_windows(raw, None).expect("valid helper response");
        assert_eq!(windows.len(), 3, "ownerless windows stay in the snapshot");
        assert_eq!(windows[1].info.pid, None);
        assert_eq!(windows[2].info.pid, None);

        // The ownerless window stacked above the target defeats the proof.
        let (_, frontmost) = attested_topmost_proof(&windows, 40, Some(4242)).unwrap();
        assert!(
            !frontmost,
            "an ownerless window above the target is not invisible to the proof"
        );

        // A pid-bound request still refuses an ownerless window as its target.
        assert!(attested_topmost_proof(&windows, 41, Some(4242)).is_none());
        assert!(attested_topmost_proof(&windows, 42, Some(4242)).is_none());
        // And a pid filter never lists them.
        assert_eq!(parse_shell_windows(raw, Some(4242)).unwrap().len(), 1);

        // With the ownerless window below the target, the proof passes.
        let raw = r#"[
            {"id":40,"pid":4242,"title":"Target","x":10,"y":10,"w":640,"h":480,"visible":true,"minimized":false,"stacking":6},
            {"id":41,"pid":-1,"title":"Ownerless","x":0,"y":0,"w":800,"h":600,"visible":true,"minimized":false,"stacking":5}
        ]"#;
        let windows = parse_shell_windows(raw, None).unwrap();
        let (_, frontmost) = attested_topmost_proof(&windows, 40, Some(4242)).unwrap();
        assert!(frontmost);
    }

    #[test]
    fn the_frontmost_proof_binds_the_target_to_its_requested_process() {
        // A window id that exists but belongs to another process is not an
        // authoritative match, even when it is the topmost window.
        let windows = vec![stacking_window(40, Some(5))]; // pid 4242
        assert!(attested_topmost_proof(&windows, 40, Some(9999)).is_none());
        let (info, frontmost) = attested_topmost_proof(&windows, 40, Some(4242)).unwrap();
        assert_eq!(info.xid, 40);
        assert!(frontmost);
        // An unknown id is not authoritative either.
        assert!(attested_topmost_proof(&windows, 41, None).is_none());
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
        let png = to_logical_frame(solid_png(800, 674), (400, 337)).unwrap();
        assert_eq!(
            crate::capture::png_dimensions_pub(&png).unwrap(),
            (400, 337)
        );
        let unscaled = solid_png(400, 337);
        assert_eq!(
            to_logical_frame(unscaled.clone(), (400, 337)),
            Some(unscaled)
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
        let windows = parse_shell_windows(raw, None).unwrap();
        assert!(exact_shell_window(&windows, 6079, 438).is_none());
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
            assert_eq!(exact_shell_window(windows, 6079, 438).unwrap().info.x, 600);
            assert_eq!(exact_shell_window(windows, 6079, 363).unwrap().info.x, 0);
            assert_eq!(focused_window(windows).unwrap(), Some((Some(6080), 47)));
            for (pid, id) in [(6079, 999), (6080, 438), (6079, 6079 << 16), (6079, 0)] {
                assert!(exact_shell_window(windows, pid, id).is_none());
            }
        }
        let duplicate = [
            shell_window(438, 6079, 0, false),
            shell_window(438, 6079, 600, false),
            shell_window(47, 6080, 1200, true),
        ];
        assert!(exact_shell_window(&duplicate, 6079, 438).is_none());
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
    fn preserves_exact_focus_from_shell_snapshot() {
        let raw = r#"[{"id":46,"pid":6079,"title":"Target","x":66,"y":32,"w":958,"h":736,"focused":false,"minimized":false,"visible":true,"stacking":2},{"id":47,"pid":6080,"title":"Sentinel","x":0,"y":0,"w":100,"h":100,"focused":true,"minimized":false,"visible":true,"stacking":3}]"#;
        let windows = parse_shell_windows(raw, None).expect("valid helper response");
        assert_eq!(windows.len(), 2);
        assert!(!windows[0].focused);
        assert!(windows[1].focused);
        assert_eq!(windows[1].info.xid, 47);
    }

    #[test]
    fn bundled_helper_uses_host_owned_modifier_badge_chips() {
        assert!(EXTENSION_SOURCE.contains("GetVersion()"));
        // v13 adds Move(id, x, y) for compositor-side window placement;
        // v14 adds GNOME 50 support with capture failing closed there.
        assert!(EXTENSION_SOURCE.contains("return 14;"));
        assert!(EXTENSION_SOURCE.contains("<method name=\"Move\">"));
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
        assert_eq!(metadata["version"], 14);
        // GNOME 50 is the newest supported Shell; 51+ stays refused.
        let shell_versions = metadata["shell-version"]
            .as_array()
            .expect("shell-version is an array");
        let versions: Vec<&str> = shell_versions.iter().filter_map(|v| v.as_str()).collect();
        assert_eq!(versions, ["45", "46", "47", "48", "49", "50"]);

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

    #[test]
    fn the_running_shell_version_property_parses_to_its_major() {
        // The session-bus property is a bare "major.minor" (GNOME 50.1
        // answers "50.1"); anything unparseable keeps the caller on its
        // tier cascade instead of guessing.
        assert_eq!(parse_shell_version_major("50.1"), Some(50));
        assert_eq!(parse_shell_version_major("51"), Some(51));
        assert_eq!(parse_shell_version_major("49.2"), Some(49));
        assert_eq!(parse_shell_version_major("not-a-version"), None);
        assert_eq!(parse_shell_version_major(""), None);
    }
}
