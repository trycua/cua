// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Background input injection for Linux via X11 XSendEvent.
//!
//! XSendEvent sends synthetic events directly to a window without changing
//! input focus — the Linux equivalent of PostMessage on Windows, and the
//! mechanism behind the cross-platform "no focus steal" contract.
//!
//! Note: a few apps check the `send_event` flag and ignore synthetic events.
//! Terminal emulators are the notable case (xterm's `allowSendEvents` is off by
//! default); those are handled out of band by writing to the pty master — see
//! `crate::tty`. We deliberately do NOT fall back to the XTest extension for
//! them, because XTest delivers to the *focused* window and would break the
//! no-focus-steal contract.

pub mod action;
use action::lock;
pub use action::Request;
pub mod delivery;
pub mod focus_guard;
pub(crate) mod focus_report;
pub mod foreground;
pub(crate) mod handback;
mod hover;
/// Low-latency ordered input batches for one target (embedders).
pub mod interactive;
mod mpx_keyboard;
mod mpx_owner;
mod xtest_drag;

pub use xtest_drag::gtk3_drag_available;
pub(crate) use xtest_drag::send_gtk3_drag;
/// One-shot targeted pointer/keyboard delivery with explicit
/// auto/background/foreground semantics (embedders).
pub mod targeted;

pub use focus_guard::FocusSnapshot;
pub use focus_report::FocusGuardReport;
pub use foreground::{FocusAfter, ForegroundOptions, ForegroundReport};
pub use hover::{
    clamp_dwell as clamp_hover_dwell, send_real_pointer_hover, send_virtual_pointer_hover,
    HoverObservation, HoverPopup, VirtualPointerHover,
};
pub use mpx_keyboard::{
    real_keyboard_input_available, send_popup_keyboard_key, send_popup_keyboard_text,
    send_popup_keyboard_text_paced, send_virtual_keyboard_key, send_virtual_keyboard_text,
    send_virtual_keyboard_text_paced, KeyboardDeliveryReport,
};

use crate::x11_mpx_pool::{
    self, PairPreference, ParkedSlave, SlavePool, XiDevice, UINPUT_POINTER_SUFFIX,
};
use crate::x11_text_plan::{self, SPARE_KEYCODE_BIND_SETTLE, SPARE_KEYCODE_IDLE};
use anyhow::{anyhow, bail, Context, Result};
use cua_driver_core::drag_path::{DragPath, CUT_SETTLE};
use cua_driver_core::pacing::{
    click_gap, multi_click_gap, DEFAULT_KEY_GAP, DEFAULT_SCROLL_TICK_GAP,
};
use cursor_overlay::{OverlayCommand, OVERLAY};
use evdev::uinput::VirtualDevice;
use evdev::{AttributeSet, EventType, InputEvent, Key, RelativeAxisType};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::fs;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::thread::sleep;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::cookie::VoidCookie;
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;

/// How `type_text` paces key delivery on X11 (see
/// [`cua_driver_core::pacing`] for the shared contract). The default,
/// `delay_ms` 0, sends keys back to back with a server round trip every
/// [`cua_driver_core::pacing::BATCH_UNITS`] keys. A positive `delay_ms`
/// holds each key [`DEFAULT_KEY_GAP`] and then waits `delay_ms`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TypePacing {
    pub delay_ms: u64,
}

impl TypePacing {
    pub fn requested(delay_ms: Option<u64>) -> Self {
        Self {
            delay_ms: cua_driver_core::pacing::delay(delay_ms),
        }
    }

    pub fn is_batched(self) -> bool {
        cua_driver_core::pacing::is_batched(self.delay_ms)
    }

    /// How long a key stays down before its release.
    pub(crate) fn hold(self) -> Duration {
        if self.is_batched() {
            Duration::ZERO
        } else {
            DEFAULT_KEY_GAP
        }
    }

    /// The pause after a key's release.
    pub(crate) fn gap(self) -> Duration {
        Duration::from_millis(self.delay_ms)
    }

    /// Whether the key just sent (the `sent`-th) ends a batch and needs a
    /// server round trip before the next one. Never in paced mode, where each
    /// key already has its own pause.
    pub(crate) fn batch_boundary(self, sent: usize) -> bool {
        self.is_batched() && sent.is_multiple_of(cua_driver_core::pacing::BATCH_UNITS)
    }
}
const PING_TIMEOUT: Duration = Duration::from_secs(1);
static PING_SERIAL: AtomicU32 = AtomicU32::new(1);

#[derive(Clone, Debug)]
pub struct VirtualPointerDrag {
    pub target_window: u64,
    pub button: u8,
    /// Screen-coordinate waypoints. The pointer presses once at `path[0]`,
    /// glides through every waypoint (arc-length interpolated), and releases
    /// once at the last point — a single continuous held drag, so a curved
    /// path (e.g. a sampled y = f(x)) draws as one smooth stroke rather than
    /// a chain of press/release dabs. Must contain >= 2 points.
    pub path: Vec<(i32, i32)>,
    pub duration_ms: u64,
    pub steps: usize,
}

/// Arc-length interpolation along a drawn path of several points. X11 rounds
/// the sampled position to pixels. The nested compositor takes fractional, window-local coordinates.
pub(crate) struct Polyline<'a, T> {
    points: &'a [(T, T)],
    distances: Vec<f64>,
}

impl<'a, T: Copy + Into<f64>> Polyline<'a, T> {
    pub(crate) fn new(points: &'a [(T, T)]) -> Result<Self> {
        anyhow::ensure!(!points.is_empty(), "drag path is empty");
        let mut distances = Vec::with_capacity(points.len());
        let mut total = 0.0;
        distances.push(total);
        for w in points.windows(2) {
            let dx = w[1].0.into() - w[0].0.into();
            let dy = w[1].1.into() - w[0].1.into();
            total += dx.hypot(dy);
            distances.push(total);
        }
        anyhow::ensure!(
            total.is_finite() && points[0].0.into().is_finite() && points[0].1.into().is_finite(),
            "drag coordinates and distances must be finite"
        );
        Ok(Self { points, distances })
    }

    pub(crate) fn at(&self, fraction: f64) -> (f64, f64) {
        let d = self.distances.last().unwrap() * fraction.clamp(0.0, 1.0);
        let i = self.distances.partition_point(|&v| v < d);
        let (x, y) = self.points[i];
        if i == 0 || self.distances[i] == d {
            return (x.into(), y.into());
        }
        let (x0, y0) = self.points[i - 1];
        let f = (d - self.distances[i - 1]) / (self.distances[i] - self.distances[i - 1]);
        (
            x0.into() + (x.into() - x0.into()) * f,
            y0.into() + (y.into() - y0.into()) * f,
        )
    }
}

impl Polyline<'_, i32> {
    fn pixel(&self, fraction: f64) -> (i32, i32) {
        let (x, y) = self.at(fraction);
        (x.round() as i32, y.round() as i32)
    }
}

/// Sample `y = f(x)` over `[x_from, x_to]` into `samples` window-local
/// waypoints. Evaluated with meval (sin/cos/^/etc.); non-finite outputs
/// (ln of a negative, 1/0, …) are dropped. Errors on a bad expression or
/// fewer than 2 finite points.
pub fn sample_function(
    expr: &str,
    x_from: f64,
    x_to: f64,
    samples: u64,
) -> Result<Vec<(f64, f64)>> {
    let parsed: meval::Expr = expr
        .parse()
        .map_err(|e| anyhow!("invalid fn '{expr}': {e}"))?;
    let f = parsed
        .bind("x")
        .map_err(|e| anyhow!("fn must be in terms of x: {e}"))?;
    let n = samples.max(2);
    let mut pts = Vec::with_capacity(n as usize);
    for i in 0..n {
        let x = x_from + (x_to - x_from) * (i as f64) / ((n - 1) as f64);
        let y = f(x);
        if x.is_finite() && y.is_finite() {
            pts.push((x, y));
        }
    }
    if pts.len() < 2 {
        bail!("fn produced fewer than 2 finite points over the domain");
    }
    Ok(pts)
}

/// XIAddMaster always creates a pointer and a keyboard together.
#[derive(Clone, Copy, Debug)]
struct MasterPointerIds {
    pointer_id: i32,
    keyboard_id: i32,
}

type Slave = ParkedSlave<VirtualDevice>;

/// A hover master has no slave. A keyboard is attached only on first use.
struct Master {
    ids: MasterPointerIds,
    name: String,
    pointer: Option<Slave>,
    keyboard: Option<Slave>,
}

/// Xlib operations and session teardown have always had to serialize. Keep
/// the corresponding devices under that same lock, so an id cannot outlive
/// its name or refer to another session's slave.
#[derive(Default)]
struct Mpx {
    is_global: bool,
    mode: MasterMode,
    nonce: u64,
    masters: HashMap<String, Master>,
    last_use: HashMap<String, Instant>,
    popups: HashMap<String, ClickPopups>,
    pointers: SlavePool<VirtualDevice>,
    keyboards: SlavePool<VirtualDevice>,
    reaping: bool,
}

type MpxGuard = std::sync::MutexGuard<'static, Mpx>;

fn mpx() -> MpxOpGuard {
    static POOL: LazyLock<Mutex<Mpx>> = LazyLock::new(|| {
        Mutex::new(Mpx {
            is_global: true,
            ..Default::default()
        })
    });
    MpxOpGuard(lock(&POOL), Vec::new())
}

static HELD_MPX_KEYS: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

/// A session's master pair is released after this much inactivity;
/// `end_session` and the startup recovery cover the explicit and crash cases.
/// In pooling mode, healthy idle uinput slaves are parked in this process and
/// reused by later sessions instead of destroyed and re-hotplugged (per-session
/// churn emits uinput disconnects and XI2 hierarchy events); under
/// [`REMOVE_MASTERS_ENV`], slaves are closed before removing the master pair.
/// Pairs are pooled unless [`REMOVE_MASTERS_ENV`] is `1`; see [`Mpx::release`].
const MPX_IDLE_TTL: Duration = Duration::from_secs(1800);
const MPX_IDLE_REAPER_PERIOD: Duration = Duration::from_secs(60);
const MPX_POPUP_QUIET: Duration = Duration::from_millis(250);
const REMOVE_MASTERS_ENV: &str = "CUA_DRIVER_RS_REMOVE_MPX_MASTERS";
// evdev 0.12.2 asserts `name.len() + 1 < UINPUT_MAX_NAME_SIZE` while building
// a device. Linux defines UINPUT_MAX_NAME_SIZE as 80, leaving 78 usable bytes.
const EVDEV_UINPUT_NAME_MAX_BYTES: usize = 78;

#[derive(Debug, thiserror::Error)]
#[error("Linux uinput device unavailable: {reason}")]
struct UinputUnavailable {
    reason: String,
}

#[derive(Default)]
struct ClickPopups {
    windows: Vec<u64>,
    removal_due: Option<Instant>,
}

struct MpxOpGuard(MpxGuard, Vec<String>);

impl std::ops::Deref for MpxOpGuard {
    type Target = Mpx;
    fn deref(&self) -> &Mpx {
        &self.0
    }
}

impl std::ops::DerefMut for MpxOpGuard {
    fn deref_mut(&mut self) -> &mut Mpx {
        &mut self.0
    }
}

impl MpxOpGuard {
    fn track<'a>(&mut self, req: Request<'_>, ids: impl Iterator<Item = &'a str>) -> Result<()> {
        let start = self.1.len();
        self.1.extend(ids.map(str::to_owned));
        let keys = &self.1[start..];
        lock(&HELD_MPX_KEYS).extend(keys.iter().cloned());
        anyhow::ensure!(req.abandoned().is_none(), action::out_of_time());
        keys.iter().for_each(|id| self.0.mark_used(id));
        Ok(())
    }
}

impl Drop for MpxOpGuard {
    fn drop(&mut self) {
        for id in &self.1 {
            if !self.0.masters.contains_key(id) && !self.0.popups.contains_key(id) {
                self.0.release(id);
            }
        }
    }
}

impl Mpx {
    fn mark_used(&mut self, cursor_id: &str) {
        self.last_use.insert(cursor_id.to_owned(), Instant::now());
        if let Some(popups) = self.popups.get_mut(cursor_id) {
            popups.removal_due = None;
        }
    }

    fn track_click_popups(&mut self, cursor_id: &str, opened: impl IntoIterator<Item = u64>) {
        let opened: Vec<_> = opened.into_iter().collect();
        let tracked = &mut self.popups;
        for (id, popups) in tracked.iter_mut() {
            if id != cursor_id {
                popups.windows.retain(|window| !opened.contains(window));
            }
        }
        let windows = &mut tracked.entry(cursor_id.to_owned()).or_default().windows;
        windows.extend(opened);
        windows.sort_unstable();
        windows.dedup();
    }

    fn popup_owner(&self, window: u64) -> Result<String> {
        self.popups
            .iter()
            .find(|(id, popups)| popups.windows.contains(&window) && self.masters.contains_key(*id))
            .map(|(id, _)| id.clone())
            .ok_or_else(|| PopupOwnerGone.into())
    }

    fn pointer(&mut self, cursor_id: &str) -> Result<&mut VirtualDevice> {
        self.masters
            .get_mut(cursor_id)
            .and_then(|m| m.pointer.as_mut())
            .map(|p| &mut p.device)
            .ok_or_else(|| anyhow!("missing uinput pointer for '{cursor_id}'"))
    }
}

#[derive(Debug, thiserror::Error)]
#[error("no live session's click opened the popup")]
pub struct PopupOwnerGone;

fn mpx_op_guard(req: Request<'_>, cursor_id: &str) -> Result<MpxOpGuard> {
    let mut pool = mpx();
    pool.track(req, std::iter::once(cursor_id))?;
    if !pool.reaping {
        pool.reaping = std::thread::Builder::new()
            .name("cua-mpx-idle-reaper".into())
            .spawn(|| loop {
                sleep(MPX_IDLE_REAPER_PERIOD);
                let mut pool = mpx();
                for id in stale_cursor_ids(&pool.last_use, Instant::now(), MPX_IDLE_TTL) {
                    tracing::info!(cursor_id = id, "releasing idle MPX master pair");
                    pool.forget(&id);
                }
            })
            .is_ok();
    }
    Ok(pool)
}

/// Sessions whose last MPX use is older than `ttl`.
fn stale_cursor_ids(
    last_use: &HashMap<String, std::time::Instant>,
    now: std::time::Instant,
    ttl: Duration,
) -> Vec<String> {
    last_use
        .iter()
        .filter(|(_, at)| now.saturating_duration_since(**at) >= ttl)
        .map(|(id, _)| id.clone())
        .collect()
}

impl Mpx {
    fn pooled_pointer_master_ids(&mut self, display: *mut x11::xlib::Display) -> Vec<i32> {
        if !self.mode.takes_from_pool() || self.pointers.is_empty() {
            return Vec::new();
        }
        let Ok(devices) = xi2_query_devices_info(display) else {
            return Vec::new();
        };
        self.pointers
            .live_attachments(&devices, x11::xinput2::XISlavePointer)
    }

    fn master_pointer_name(&mut self, cursor_id: &str) -> String {
        self.nonce = self.nonce.wrapping_add(1);
        let nonce = self.nonce;
        if let Ok(owner) = mpx_owner::Owner::current() {
            return owner.master_name(nonce);
        }
        // Unknown procfs identity cannot safely participate in automatic recovery.
        // Preserve ordinary operation, with the legacy name and cleanup behavior.
        let prefix = "CUA ";
        let suffix = format!(" mp-{}-{nonce}", std::process::id());
        let max_cursor_bytes = EVDEV_UINPUT_NAME_MAX_BYTES.saturating_sub(
            prefix.len() + suffix.len() + x11_mpx_pool::MAX_UINPUT_SLAVE_SUFFIX_LEN,
        );
        let cursor_id = sanitize_device_name(cursor_id);
        format!(
            "{prefix}{}{suffix}",
            truncate_utf8(&cursor_id, max_cursor_bytes)
        )
    }
}

fn slave_pointer_name(master_name: &str) -> String {
    format!("{master_name}{UINPUT_POINTER_SUFFIX}")
}

fn truncate_utf8(value: &str, max_bytes: usize) -> &str {
    let mut end = value.len().min(max_bytes);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

fn sanitize_device_name(value: &str) -> String {
    value
        .chars()
        .map(|ch| if ch.is_control() { '_' } else { ch })
        .collect()
}

fn normalize_uinput_device_name(name: &str) -> String {
    let sanitized = sanitize_device_name(name);
    truncate_utf8(&sanitized, EVDEV_UINPUT_NAME_MAX_BYTES).to_owned()
}

fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("unknown panic")
}

pub(crate) fn uinput_unavailable(reason: impl Into<String>) -> anyhow::Error {
    UinputUnavailable {
        reason: reason.into(),
    }
    .into()
}

fn guarded_uinput_creation<T>(name: &str, create: impl FnOnce(&str) -> Result<T>) -> Result<T> {
    let name = normalize_uinput_device_name(name);
    match catch_unwind(AssertUnwindSafe(|| create(&name))) {
        Ok(Ok(device)) => Ok(device),
        Ok(Err(error)) => Err(uinput_unavailable(error.to_string())),
        Err(payload) => Err(uinput_unavailable(format!(
            "device creation panicked: {}",
            panic_payload_message(payload.as_ref())
        ))),
    }
}

pub fn is_uinput_unavailable(error: &anyhow::Error) -> bool {
    error.downcast_ref::<UinputUnavailable>().is_some()
}

fn master_pointer_device_name(master_name: &str) -> String {
    format!("{master_name} pointer")
}

struct XlibDisplay(*mut x11::xlib::Display);

impl Drop for XlibDisplay {
    fn drop(&mut self) {
        unsafe { x11::xlib::XCloseDisplay(self.0) };
    }
}

fn open_display() -> Result<XlibDisplay> {
    static THREADS: LazyLock<bool> = LazyLock::new(|| unsafe { x11::xlib::XInitThreads() != 0 });
    if !*THREADS {
        bail!("XInitThreads failed");
    }
    let display = unsafe { x11::xlib::XOpenDisplay(ptr::null()) };
    if display.is_null() {
        bail!("XOpenDisplay returned null");
    }
    Ok(XlibDisplay(display))
}

fn require_xi2(display: *mut x11::xlib::Display) -> Result<()> {
    let (mut major, mut minor) = (2, 3);
    let rc = unsafe { x11::xinput2::XIQueryVersion(display, &mut major, &mut minor) };
    if rc != 0 {
        bail!("XIQueryVersion failed with status {rc}");
    }
    Ok(())
}

fn xi2_query_devices_info(display: *mut x11::xlib::Display) -> Result<Vec<XiDevice>> {
    let mut count = 0;
    let ptr =
        unsafe { x11::xinput2::XIQueryDevice(display, x11::xinput2::XIAllDevices, &mut count) };
    if ptr.is_null() {
        bail!("XIQueryDevice returned null");
    }
    let mut out = Vec::with_capacity(usize::try_from(count).unwrap_or(0));
    for i in 0..count {
        let info = unsafe { *ptr.add(i as usize) };
        let name = if info.name.is_null() {
            String::new()
        } else {
            unsafe { CStr::from_ptr(info.name) }
                .to_string_lossy()
                .into_owned()
        };
        out.push(XiDevice {
            device_id: info.deviceid,
            use_: info._use,
            attachment: info.attachment,
            enabled: info.enabled != 0,
            name,
        });
    }
    unsafe { x11::xinput2::XIFreeDeviceInfo(ptr) };
    Ok(out)
}

fn xi2_query_devices(display: *mut x11::xlib::Display) -> Result<Vec<(i32, i32, String)>> {
    Ok(xi2_query_devices_info(display)?
        .into_iter()
        .map(|device| (device.device_id, device.use_, device.name))
        .collect())
}

fn x_server_vendor(display: *mut x11::xlib::Display) -> String {
    let ptr = unsafe { x11::xlib::XServerVendor(display) };
    if ptr.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned()
}

fn supports_parallel_pointer_injection(display: *mut x11::xlib::Display) -> Result<()> {
    let vendor = x_server_vendor(display);
    if vendor.to_ascii_lowercase().contains("tigervnc") {
        bail!(
            "parallel_mouse_drag is not supported on this X server ('{vendor}'). \
             Xtigervnc exposes only its built-in VNC/XTEST devices, so Linux uinput/libinput \
             pointers cannot become real X input devices here."
        );
    }
    if x_server_exe_name().as_deref() == Some("Xtigervnc") {
        let display_name = std::env::var("DISPLAY").unwrap_or_else(|_| "<unknown>".to_owned());
        bail!(
            "parallel_mouse_drag is not supported on display {display_name} because the active X server is Xtigervnc. \
             Xtigervnc exposes only its built-in VNC/XTEST devices, so Linux uinput/libinput pointers \
             cannot become real X input devices in this environment."
        );
    }
    Ok(())
}

pub fn check_parallel_pointer_support() -> Result<()> {
    with_display(supports_parallel_pointer_injection)
}

fn with_display<T>(run: impl FnOnce(*mut x11::xlib::Display) -> Result<T>) -> Result<T> {
    let display = open_display()?;
    run(display.0)
}

fn with_virtual_pointer<T>(run: impl FnOnce(*mut x11::xlib::Display) -> Result<T>) -> Result<T> {
    with_display(|display| {
        supports_parallel_pointer_injection(display)?;
        run(display)
    })
}

/// The file name of the X server binary backing `DISPLAY`, read from the PID in
/// the server's standard `/tmp/.X{N}-lock` file. Used to recognise servers that
/// can't expose uinput/libinput pointers as real X input slaves.
fn x_server_exe_name() -> Option<String> {
    let display = std::env::var("DISPLAY").unwrap_or_default();
    let display_num = display
        .rsplit(':')
        .next()?
        .split('.')
        .next()?
        .trim()
        .parse::<u32>()
        .ok()?;
    let lock_path = format!("/tmp/.X{display_num}-lock");
    let pid = fs::read_to_string(lock_path)
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()?;
    if let Ok(exe) = fs::read_link(format!("/proc/{pid}/exe")) {
        if let Some(name) = exe.file_name().and_then(|n| n.to_str()) {
            return Some(name.to_owned());
        }
    }
    fs::read_to_string(format!("/proc/{pid}/comm"))
        .ok()
        .map(|s| s.trim().to_owned())
}

/// True when `DISPLAY` is served by a headless Xvfb. Xvfb has no udev/libinput
/// hotplug, so a uinput device never becomes an X input slave — the whole MPX
/// real-input path (master pointer + uinput slave + shield grab) can never
/// work, and `Mpx::ensure_master` would otherwise burn the 5 s slave-bind
/// timeout per attempt before failing.
fn is_xvfb_process_running() -> bool {
    x_server_exe_name().as_deref() == Some("Xvfb")
}

/// Cheap up-front probe (no device creation, no slave-bind wait) for whether the
/// no-focus-steal MPX real-input pointer path can work on this X server. Lets the
/// click/scroll tools decide whether to attempt the MPX path or go straight to
/// the legacy XSendEvent fallback, without paying the multi-second uinput
/// slave-bind timeout on servers (Xvfb, Xtigervnc) where it can never succeed.
///
/// NOTE: this only rules out the servers known to lack uinput→X-slave hotplug.
/// A `true` result means "worth attempting"; the per-action call still fails
/// gracefully (and the caller falls back) if the slave never binds.
fn real_pointer_capabilities_available(
    server_supported: bool,
    xvfb: bool,
    uinput_accessible: bool,
    unsafe_hotplug_session: bool,
) -> bool {
    server_supported && !xvfb && uinput_accessible && !unsafe_hotplug_session
}

pub(crate) fn uinput_accessible() -> bool {
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/uinput")
        .is_ok()
}

pub fn real_pointer_input_available() -> bool {
    // KDE Plasma 6 / Qt 6.11 applications on X11 can crash session-wide when
    // an ephemeral uinput pointer is hotplugged into Xorg. Foreground input
    // does not need that device: XTEST after activation still works. Do not
    // even probe /dev/uinput there. Creating the device is itself the
    // dangerous operation; a later fallback is too late once Xorg has
    // announced the hotplug to Qt clients.
    if crate::desktop::kde_x11() {
        return false;
    }

    // `Mpx::ensure_master` creates an XI2 master before attaching the
    // uinput slave. If this process cannot open /dev/uinput, attempting that
    // path on every click/scroll would create and abandon an XInput master
    // pair until Xorg terminates the client with BadAlloc. Skip MPX entirely
    // when the required device is inaccessible.
    if !uinput_accessible() {
        return false;
    }
    real_pointer_capabilities_available(
        check_parallel_pointer_support().is_ok(),
        is_xvfb_process_running(),
        true,
        false,
    )
}

fn reject_unsafe_hotplug_session(unsafe_hotplug_session: bool, recovery: &str) -> Result<()> {
    if let Some(reason) = x11_mpx_pool::unsafe_hotplug_refusal(unsafe_hotplug_session, recovery) {
        return Err(uinput_unavailable(reason));
    }
    Ok(())
}

impl Mpx {
    fn ensure_master(
        &mut self,
        req: Request<'_>,
        display: *mut x11::xlib::Display,
        cursor_id: &str,
        unsafe_hotplug_session: bool,
    ) -> Result<MasterPointerIds> {
        reject_unsafe_hotplug_session(
            unsafe_hotplug_session,
            "retry with delivery_mode='foreground'",
        )?;
        if let Some(master) = self.masters.get(cursor_id) {
            return Ok(master.ids);
        }
        self.take_master_pair(req, display, cursor_id)
    }

    fn pointer_for(
        &mut self,
        req: Request<'_>,
        display: *mut x11::xlib::Display,
        cursor_id: &str,
    ) -> Result<(MasterPointerIds, &mut VirtualDevice)> {
        let ids = self.ensure_master(req, display, cursor_id, crate::desktop::kde_x11())?;
        Ok((ids, self.pointer(cursor_id)?))
    }
}

fn plug_fresh_uinput_pointer(
    req: Request<'_>,
    display: *mut x11::xlib::Display,
    base: &str,
) -> Result<Slave> {
    let device_name = normalize_uinput_device_name(&slave_pointer_name(base));
    let device = create_uinput_pointer(&device_name)?;
    let slave_id = wait_for_slave_id(
        req,
        display,
        &device_name,
        x11::xinput2::XISlavePointer,
        Duration::from_secs(5),
    )?;
    Ok(Slave {
        device,
        slave_id,
        device_name,
    })
}

impl Mpx {
    fn acquire_pointer_for_claimed_pair(
        &mut self,
        req: Request<'_>,
        display: *mut x11::xlib::Display,
        base: &str,
        pair: &ClaimedPair,
    ) -> Result<(Slave, bool)> {
        let devices = xi2_query_devices_info(display)?;
        let reused =
            self.pointers
                .take_matching(&devices, x11::xinput2::XISlavePointer, pair.pointer_id);
        if let Some((parked, attachment)) = reused {
            if x11_mpx_pool::needs_reattach(attachment, pair.pointer_id) {
                attach_slave_to_master(display, parked.slave_id, pair.pointer_id)?;
                set_flat_pointer_accel(display, parked.slave_id);
            }
            return Ok((parked, true));
        }
        // Every parked pointer vanished between the pre-claim scan and claim.
        let pointer = plug_fresh_uinput_pointer(req, display, base)?;
        attach_slave_to_master(display, pointer.slave_id, pair.pointer_id)?;
        set_flat_pointer_accel(display, pointer.slave_id);
        Ok((pointer, false))
    }

    /// Reuse a parked uinput pointer when one is still live in pooling mode (or
    /// plug a fresh one in first on a server with no parked pointer), take a master
    /// pair (from the pool unless [`REMOVE_MASTERS_ENV`] is `1`, else a fresh one),
    /// and attach the pointer when it is not already attached to that master.
    fn take_master_pair(
        &mut self,
        req: Request<'_>,
        display: *mut x11::xlib::Display,
        cursor_id: &str,
    ) -> Result<MasterPointerIds> {
        require_xi2(display)?;

        let mode = self.mode;
        let base = self.master_pointer_name(cursor_id);
        let live_attachments = self.pooled_pointer_master_ids(display);
        let (pair, pointer, reused_slave) = if !live_attachments.is_empty() {
            // A live parked uinput pointer already proves this X server hotplugs
            // uinput devices. Prefer a claimable master pair it is already attached
            // to so reuse emits no XIChangeHierarchy request at all.
            let pair = MasterEvents::Core.take(
                mode,
                display,
                &base,
                PairPreference::Prefer(&live_attachments),
            )?;
            match self.acquire_pointer_for_claimed_pair(req, display, &base, &pair) {
                Ok((pointer, reused_slave)) => (pair, pointer, reused_slave),
                Err(error) => {
                    mode.release_pair(display, pair.pointer_id, &pair.pointer_name);
                    return Err(error);
                }
            }
        } else {
            // The uinput slave must show up as an X device before any master pair
            // is taken or added. A server without uinput hotplug (no udev/libinput)
            // then fails here with its hierarchy untouched, and never gains a pair
            // that could only be removed again.
            let pointer = plug_fresh_uinput_pointer(req, display, &base)?;
            let pair = MasterEvents::Core.take(mode, display, &base, PairPreference::Any)?;
            if let Err(error) = attach_slave_to_master(display, pointer.slave_id, pair.pointer_id) {
                mode.release_pair(display, pair.pointer_id, &pair.pointer_name);
                return Err(error);
            }
            set_flat_pointer_accel(display, pointer.slave_id);
            (pair, pointer, false)
        };
        tracing::debug!(
            cursor_id,
            pointer_id = pair.pointer_id,
            added = pair.added,
            reused_slave,
            "took MPX master pair"
        );

        Ok(self.attach(cursor_id, pair, Some(pointer)))
    }

    fn attach(
        &mut self,
        cursor_id: &str,
        pair: ClaimedPair,
        pointer: Option<Slave>,
    ) -> MasterPointerIds {
        let ids = MasterPointerIds {
            pointer_id: pair.pointer_id,
            keyboard_id: pair.keyboard_id,
        };
        self.masters.insert(
            cursor_id.to_owned(),
            Master {
                ids,
                name: pair.pointer_name,
                pointer,
                keyboard: None,
            },
        );
        ids
    }

    fn forget(&mut self, cursor_id: &str) {
        if !cursor_id.ends_with(hover::HOVER_KEY_SUFFIX) {
            self.forget(&hover::hover_key(cursor_id));
        }
        match self.popups.get_mut(cursor_id) {
            Some(popups) if popups.removal_due.is_some() => {}
            Some(popups) if !popups.windows.is_empty() => {
                let remove_by = self
                    .last_use
                    .get(cursor_id)
                    .copied()
                    .unwrap_or_else(Instant::now)
                    + MPX_IDLE_TTL;
                match spawn_popup_waiter(cursor_id.to_owned(), remove_by) {
                    Ok(_) => {
                        popups.removal_due = Some(remove_by);
                        self.last_use.remove(cursor_id);
                    }
                    Err(error) => tracing::warn!(cursor_id, %error, "MPX popup waiter not started"),
                }
            }
            _ => self.release(cursor_id),
        }
    }
}

pub fn forget_master_pointer(cursor_id: &str) {
    let held = {
        let keys = lock(&HELD_MPX_KEYS);
        keys.contains(cursor_id)
            || (!cursor_id.ends_with(hover::HOVER_KEY_SUFFIX)
                && keys.contains(&hover::hover_key(cursor_id)))
    };
    if held {
        mpx().forget(cursor_id);
    }
}

pub(crate) fn release_runtime_master_pairs(prefix: &str) {
    if !prefix.is_empty() && lock(&HELD_MPX_KEYS).iter().any(|id| id.starts_with(prefix)) {
        mpx().clear_held_state(prefix);
    }
}

pub(crate) fn release_all_master_pairs() {
    mpx().clear_held_state("");
}

fn popups_mapped(windows: &[u64]) -> Option<bool> {
    let (conn, _) = RustConnection::connect(None).ok()?;
    let mut mapped = false;
    for &window in windows {
        match conn.get_window_attributes(window as Window).ok()?.reply() {
            Ok(attrs) => mapped |= attrs.map_state == MapState::VIEWABLE,
            Err(x11rb::errors::ReplyError::X11Error(_)) => {}
            Err(_) => return None,
        }
    }
    Some(mapped)
}

fn popup_wait_over(mapped: Option<bool>, quiet: &mut Option<Instant>, remove_by: Instant) -> bool {
    let now = Instant::now();
    *quiet = (mapped == Some(false)).then(|| quiet.unwrap_or(now));
    quiet.is_some_and(|since| now - since >= MPX_POPUP_QUIET) || now >= remove_by
}

fn spawn_popup_waiter(cursor_id: String, remove_by: Instant) -> Result<()> {
    std::thread::Builder::new()
        .name("cua-mpx-popup-wait".into())
        .spawn(move || {
            let mut quiet = None;
            loop {
                sleep(Duration::from_millis(100));
                let mut pool = mpx();
                let Some(popups) = pool.popups.get(&cursor_id) else {
                    return;
                };
                if popups.removal_due != Some(remove_by) {
                    return;
                }
                if popup_wait_over(popups_mapped(&popups.windows), &mut quiet, remove_by) {
                    return pool.release(&cursor_id);
                }
            }
        })?;
    Ok(())
}

impl Mpx {
    /// Release the session's master pair.
    ///
    /// In pooling mode (default), healthy idle uinput slaves whose master is still
    /// live are parked inside this process for reuse by later sessions (closed once
    /// when the process exits, avoiding kernel uinput disconnect/hotplug and XI2
    /// hierarchy churn on every session end or idle expiry); slaves with stuck
    /// buttons/modifiers or a vanished master are closed immediately so the kernel
    /// clears them. The master pair itself is parked and its holder mark cleared.
    ///
    /// Unless [`REMOVE_MASTERS_ENV`] is `1`, never `XIRemoveMaster`: every Qt 6.5+
    /// client on the display segfaults when any master device is removed
    /// (QTBUG-146876, trycua/cua#7325), and mutter 42.x crashes on the hierarchy
    /// churn. Under [`REMOVE_MASTERS_ENV`], the uinput slaves are closed before
    /// removing the pair so Xorg does not return them to the virtual core devices.
    fn release(&mut self, cursor_id: &str) {
        self.release_inner(cursor_id);
        if self.is_global {
            lock(&HELD_MPX_KEYS).remove(cursor_id);
        }
    }

    fn release_inner(&mut self, cursor_id: &str) {
        self.last_use.remove(cursor_id);
        self.popups.remove(cursor_id);
        let Some(Master {
            ids,
            name: pointer_name,
            pointer,
            keyboard,
        }) = self.masters.remove(cursor_id)
        else {
            return;
        };
        let Ok(display) = open_display() else {
            return;
        };
        let display = display.0;
        let mode = self.mode;
        let (mut parked_pointer, mut parked_keyboard) = (false, false);
        if mode.takes_from_pool() && (pointer.is_some() || keyboard.is_some()) {
            let state = master_input(display, ids.pointer_id);
            let master_live = state.is_some();
            let pointer_idle = state.as_ref().is_some_and(|state| state.buttons == 0);
            let keyboard_idle = state.as_ref().is_some_and(|state| state.mods.base == 0);
            if let Some(pointer) = pointer
                .filter(|_| x11_mpx_pool::should_park_uinput(true, master_live, pointer_idle))
            {
                self.pointers.push(pointer);
                parked_pointer = true;
            }
            if let Some(keyboard) = keyboard
                .filter(|_| x11_mpx_pool::should_park_uinput(true, master_live, keyboard_idle))
            {
                self.keyboards.push(keyboard);
                parked_keyboard = true;
            }
        } else {
            drop(pointer);
            drop(keyboard);
        }
        mode.release_pair(display, ids.pointer_id, &pointer_name);
        tracing::debug!(
            cursor_id,
            pointer_id = ids.pointer_id,
            parked_pointer,
            parked_keyboard,
            "released MPX master pair"
        );
    }

    fn clear_held_state(&mut self, prefix: &str) {
        let ids = self.masters.keys().filter(|id| id.starts_with(prefix));
        for id in ids.cloned().collect::<Vec<_>>() {
            self.release(&id);
        }
        self.last_use.retain(|id, _| !id.starts_with(prefix));
        self.popups.retain(|id, _| !id.starts_with(prefix));
        if self.is_global {
            lock(&HELD_MPX_KEYS).retain(|id| !id.starts_with(prefix));
        }
    }
}

/// Device property on a pooled master pointer naming the process that holds
/// the pair ([`mpx_owner::Owner::holder_token`]); empty when the pair is free.
const MPX_HOLDER_PROPERTY: &std::ffi::CStr = c"_CUA_MPX_HOLDER";
/// Holder mark of a process whose identity procfs cannot prove. Nobody can
/// tell whether it is gone, so only that process frees the pair again.
const UNVERIFIABLE_HOLDER: &[u8] = b"?";

/// Who holds a pooled master pair, read from its holder mark (or, with no
/// mark, from the creator encoded in the master's name).
#[derive(Clone, Debug, PartialEq, Eq)]
enum PairHolder {
    Free,
    Owner(mpx_owner::Owner),
    /// Not a Cua pair, or a holder nobody can verify: never touched.
    Unknown,
}

fn pair_holder(mark: Option<&[u8]>, pointer_name: &str) -> PairHolder {
    let owner = match mark {
        Some([]) => return PairHolder::Free,
        Some(token) => mpx_owner::Owner::from_holder_token(token),
        // A pair just added (or added by a driver from before the pool) has no
        // mark yet; its creator, encoded atomically in the name, holds it.
        None => mpx_owner::Owner::from_pointer_name(pointer_name),
    };
    owner.map_or(PairHolder::Unknown, PairHolder::Owner)
}

/// A pair can be taken when it is free or its holder is provably gone.
fn pair_claimable(holder: &PairHolder, gone: impl Fn(&mpx_owner::Owner) -> bool) -> bool {
    match holder {
        PairHolder::Free => true,
        PairHolder::Owner(owner) => gone(owner),
        PairHolder::Unknown => false,
    }
}

#[derive(Clone, Debug)]
struct ClaimedPair {
    pointer_id: i32,
    keyboard_id: i32,
    pointer_name: String,
    added: bool,
}

/// Master pointers with their paired master keyboard (`attachment`).
fn xi2_master_pointers(display: *mut x11::xlib::Display) -> Result<Vec<(i32, i32, String)>> {
    let mut count = 0;
    let ptr = unsafe {
        x11::xinput2::XIQueryDevice(display, x11::xinput2::XIAllMasterDevices, &mut count)
    };
    if ptr.is_null() {
        bail!("XIQueryDevice returned null");
    }
    let mut out = Vec::new();
    for i in 0..count {
        let info = unsafe { *ptr.add(i as usize) };
        if info._use != x11::xinput2::XIMasterPointer || info.name.is_null() {
            continue;
        }
        let name = unsafe { CStr::from_ptr(info.name) }
            .to_string_lossy()
            .into_owned();
        out.push((info.deviceid, info.attachment, name));
    }
    unsafe { x11::xinput2::XIFreeDeviceInfo(ptr) };
    Ok(out)
}

fn holder_atom(display: *mut x11::xlib::Display) -> x11::xlib::Atom {
    unsafe { x11::xlib::XInternAtom(display, MPX_HOLDER_PROPERTY.as_ptr(), x11::xlib::False) }
}

/// The holder mark on `pointer_id`, or `None` when it has none.
fn read_holder_mark(
    display: *mut x11::xlib::Display,
    pointer_id: i32,
    atom: x11::xlib::Atom,
) -> Option<Vec<u8>> {
    let mut type_ret: x11::xlib::Atom = 0;
    let mut format_ret: std::os::raw::c_int = 0;
    let mut num_items: std::os::raw::c_ulong = 0;
    let mut bytes_after: std::os::raw::c_ulong = 0;
    let mut data: *mut std::os::raw::c_uchar = ptr::null_mut();
    let previous_handler = unsafe { x11::xlib::XSetErrorHandler(Some(ignore_x_error)) };
    let rc = unsafe {
        x11::xinput2::XIGetProperty(
            display,
            pointer_id,
            atom,
            0,
            64,
            x11::xlib::False,
            x11::xlib::XA_STRING,
            &mut type_ret,
            &mut format_ret,
            &mut num_items,
            &mut bytes_after,
            &mut data,
        )
    };
    unsafe { x11::xlib::XSetErrorHandler(previous_handler) };
    let mark =
        (rc == x11::xlib::Success as i32 && type_ret == x11::xlib::XA_STRING && format_ret == 8)
            .then(|| {
                if data.is_null() || num_items == 0 {
                    Vec::new()
                } else {
                    unsafe { std::slice::from_raw_parts(data, num_items as usize) }.to_vec()
                }
            });
    if !data.is_null() {
        unsafe { x11::xlib::XFree(data as *mut _) };
    }
    mark
}

fn write_holder_mark(
    display: *mut x11::xlib::Display,
    pointer_id: i32,
    atom: x11::xlib::Atom,
    mark: &[u8],
) {
    // Xlib copies the bytes; an empty mark still needs a valid pointer.
    let mut bytes = mark.to_vec();
    bytes.push(0);
    let previous_handler = unsafe { x11::xlib::XSetErrorHandler(Some(ignore_x_error)) };
    unsafe {
        x11::xinput2::XIChangeProperty(
            display,
            pointer_id,
            atom,
            x11::xlib::XA_STRING,
            8,
            x11::xlib::PropModeReplace,
            bytes.as_mut_ptr(),
            mark.len() as std::os::raw::c_int,
        );
        x11::xlib::XSync(display, 0);
        x11::xlib::XSetErrorHandler(previous_handler);
    }
}

/// This process's holder mark.
fn own_holder_mark(owner: Option<&mpx_owner::Owner>) -> Vec<u8> {
    owner.map_or_else(
        || UNVERIFIABLE_HOLDER.to_vec(),
        |owner| owner.holder_token().into_bytes(),
    )
}

/// Run `f` under `XGrabServer`, so no other client (another driver process
/// included) changes the hierarchy or a holder mark between our read and
/// write. A panic under the grab would freeze the whole desktop until this
/// process dies, so it is caught and the grab always released. Pass the
/// grabbed connection down to removal instead of acquiring a nested grab.
fn with_server_grabbed<T>(
    display: *mut x11::xlib::Display,
    f: impl FnOnce(&ServerGrab) -> Result<T>,
) -> Result<T> {
    unsafe { x11::xlib::XGrabServer(display) };
    let result = catch_unwind(AssertUnwindSafe(|| f(&ServerGrab(display))));
    match result {
        Ok(result) => result,
        Err(payload) => Err(anyhow!(
            "MPX pool operation panicked (server grab released): {}",
            panic_payload_message(payload.as_ref())
        )),
    }
}

/// XIAddMaster's send_core is fixed for the lifetime of a master. A core
/// button event would trip click-to-focus grabs even on a later pool reuse.
/// Keep XI-only pairs out of the core pool (including older driver processes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MasterEvents {
    Core,
    XiOnly,
}

impl MasterEvents {
    fn prefix(self) -> &'static str {
        match self {
            Self::Core => "CUA ",
            Self::XiOnly => "CUA-XI2 ",
        }
    }

    fn take(
        self,
        mode: MasterMode,
        display: *mut x11::xlib::Display,
        base: &str,
        preference: PairPreference<'_>,
    ) -> Result<ClaimedPair> {
        let base = base.replacen(Self::Core.prefix(), self.prefix(), 1);
        if mode.takes_from_pool() {
            claim_master_pair(display, &base, self, preference)
        } else {
            add_master_pair(display, &base, self)
        }
    }
}

/// Take a free master pair (or one whose holder is provably gone) and mark it
/// as ours; add a new pair named `base` only when none can be taken.
fn claim_master_pair(
    display: *mut x11::xlib::Display,
    base: &str,
    events: MasterEvents,
    preference: PairPreference<'_>,
) -> Result<ClaimedPair> {
    let current = mpx_owner::Owner::current().ok();
    let mark = own_holder_mark(current.as_ref());
    let atom = holder_atom(display);
    if atom == 0 {
        bail!("could not intern {MPX_HOLDER_PROPERTY:?}");
    }
    with_server_grabbed(display, |_| {
        let mut claimable = Vec::new();
        for (pointer_id, keyboard_id, name) in xi2_master_pointers(display)? {
            if !name.starts_with(events.prefix()) {
                continue;
            }
            let holder = pair_holder(
                read_holder_mark(display, pointer_id, atom).as_deref(),
                &name,
            );
            let gone = |owner: &mpx_owner::Owner| {
                current
                    .as_ref()
                    .is_some_and(|current| owner.stale_in(current))
            };
            if pair_claimable(&holder, gone) {
                claimable.push((pointer_id, keyboard_id, name));
            }
        }
        let claimable_ids: Vec<i32> = claimable.iter().map(|(id, _, _)| *id).collect();
        if let Some(index) = x11_mpx_pool::pick_claimable_pair(&claimable_ids, preference) {
            let (pointer_id, keyboard_id, pointer_name) = claimable.swap_remove(index);
            write_holder_mark(display, pointer_id, atom, &mark);
            return Ok(ClaimedPair {
                pointer_id,
                keyboard_id,
                pointer_name,
                added: false,
            });
        }

        let pair = add_master_pair(display, base, events)?;
        write_holder_mark(display, pair.pointer_id, atom, &mark);
        Ok(pair)
    })
}

fn add_master_pair(
    display: *mut x11::xlib::Display,
    base: &str,
    events: MasterEvents,
) -> Result<ClaimedPair> {
    let mut change = x11::xinput2::XIAnyHierarchyChangeInfo::default();
    let name = CString::new(base)?;
    unsafe {
        let add = change.add();
        (*add)._type = x11::xinput2::XIAddMaster;
        (*add).name = name.as_ptr() as *mut _;
        // The uinput and hover paths also serve core-only clients.
        (*add).send_core = i32::from(events == MasterEvents::Core);
        (*add).enable = 1;
    }
    let rc = unsafe { x11::xinput2::XIChangeHierarchy(display, &mut change, 1) };
    unsafe { x11::xlib::XSync(display, 0) };
    if rc != 0 {
        bail!("XIChangeHierarchy(XIAddMaster) failed with status {rc}");
    }
    let pointer_name = master_pointer_device_name(base);
    let (pointer_id, keyboard_id, _) = xi2_master_pointers(display)?
        .into_iter()
        .find(|(_, _, name)| *name == pointer_name)
        .ok_or_else(|| anyhow!("failed to locate created master pointer '{pointer_name}'"))?;
    Ok(ClaimedPair {
        pointer_id,
        keyboard_id,
        pointer_name,
        added: true,
    })
}

/// Park a pair's cursor in the bottom-right corner of the screen and mark the
/// pair free. Any healthy uinput slaves are already parked or closed.
fn free_master_pair(display: *mut x11::xlib::Display, pointer_id: i32) {
    let screen = unsafe { x11::xlib::XDefaultScreen(display) };
    let width = unsafe { x11::xlib::XDisplayWidth(display, screen) };
    let height = unsafe { x11::xlib::XDisplayHeight(display, screen) };
    let root = unsafe { x11::xlib::XDefaultRootWindow(display) };
    let previous_handler = unsafe { x11::xlib::XSetErrorHandler(Some(ignore_x_error)) };
    unsafe {
        x11::xinput2::XIWarpPointer(
            display,
            pointer_id,
            0,
            root,
            0.0,
            0.0,
            0,
            0,
            f64::from((width - 1).max(0)),
            f64::from((height - 1).max(0)),
        );
        x11::xlib::XSync(display, 0);
        x11::xlib::XSetErrorHandler(previous_handler);
    }
    let atom = holder_atom(display);
    if atom != 0 {
        write_holder_mark(display, pointer_id, atom, b"");
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OrphanPairAction {
    Free,
    Reap,
    SkipLivePeer,
    SkipForeignDomain,
    SkipUnverifiable,
    SkipUnknownHolder,
}

fn classify_orphan_pair(
    mode: MasterMode,
    mark: Option<&[u8]>,
    holder: &PairHolder,
    current: &mpx_owner::Owner,
    stale: impl Fn(&mpx_owner::Owner) -> bool,
    creator_gone: impl FnOnce() -> bool,
) -> OrphanPairAction {
    use OrphanPairAction::*;
    match holder {
        _ if mode.reaps(holder, stale, creator_gone) => Reap,
        PairHolder::Free => Free,
        PairHolder::Owner(other) if other.domain == current.domain => SkipLivePeer,
        PairHolder::Owner(_) => SkipForeignDomain,
        PairHolder::Unknown if mark == Some(UNVERIFIABLE_HOLDER) => SkipUnverifiable,
        PairHolder::Unknown => SkipUnknownHolder,
    }
}

type OrphanRecord = (i32, String, OrphanPairAction, Option<String>);

/// Recover only pairs whose holder is provably gone in this ownership domain.
pub(crate) fn release_orphaned_master_pairs() {
    if crate::desktop::desktop() != crate::desktop::Desktop::X11 {
        return;
    }
    let Ok(owner) = mpx_owner::Owner::current() else {
        return;
    };
    let pool = mpx();
    let Ok(connection) = open_display() else {
        return;
    };
    let display = connection.0;
    let atom = holder_atom(display);
    if atom == 0 {
        drop((connection, pool));
        tracing::warn!("MPX orphan recovery skipped: could not intern {MPX_HOLDER_PROPERTY:?}");
        return;
    }
    let mode = pool.mode;
    // Defer all logging until both the server grab and MPX lock are released.
    let result = with_server_grabbed(display, |grab| {
        let mut logs = Vec::new();
        for (pointer_id, _, name) in xi2_master_pointers(display)? {
            if !name.starts_with(MasterEvents::Core.prefix())
                && !name.starts_with(MasterEvents::XiOnly.prefix())
            {
                continue;
            }
            let mark = read_holder_mark(display, pointer_id, atom);
            let holder = pair_holder(mark.as_deref(), &name);
            let creator_gone = || {
                mpx_owner::Owner::from_pointer_name(&name)
                    .is_some_and(|creator| creator.stale_in(&owner))
            };
            let stale = |holder: &mpx_owner::Owner| holder.stale_in(&owner);
            let action =
                classify_orphan_pair(mode, mark.as_deref(), &holder, &owner, stale, creator_gone);
            let error = match action {
                OrphanPairAction::Reap => mode.retire(grab, pointer_id, &name).err(),
                _ => None,
            };
            logs.push((pointer_id, name, action, error.map(|e| e.to_string())));
        }
        Ok(logs)
    });
    drop((connection, pool));
    match result {
        Ok(logs) => emit_orphan_logs(mode, logs),
        Err(error) => tracing::warn!("MPX orphan recovery incomplete: {error}"),
    }
}

fn emit_orphan_logs(mode: MasterMode, logs: Vec<OrphanRecord>) {
    use OrphanPairAction::*;
    for (pointer_id, name, action, error) in logs {
        let skip =
            |why: &str| tracing::debug!(pointer_id, %name, "skipping CUA MPX master pair {why}");
        match action {
            Free => {}
            Reap => {
                if let Some(error) = error {
                    tracing::warn!(pointer_id, %error, "MPX master pair not removed");
                    continue;
                }
                match mode {
                    MasterMode::Pool => tracing::info!(
                        device_id = pointer_id,
                        "returned orphaned Cua MPX master pair to the pool"
                    ),
                    MasterMode::Remove => tracing::info!(
                        device_id = pointer_id,
                        "removed orphaned Cua MPX master pair"
                    ),
                }
            }
            SkipLivePeer => skip("held by live peer"),
            SkipForeignDomain => skip("held by foreign-domain owner"),
            SkipUnverifiable => skip("with unverifiable live holder mark"),
            SkipUnknownHolder => {
                tracing::warn!(pointer_id, %name, "skipping CUA MPX master pair with unknown or malformed holder")
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MasterMode {
    Pool,
    Remove,
}

impl Default for MasterMode {
    fn default() -> Self {
        Self::from_env(std::env::var(REMOVE_MASTERS_ENV).ok().as_deref())
    }
}

impl MasterMode {
    fn from_env(value: Option<&str>) -> Self {
        if value == Some("1") {
            Self::Remove
        } else {
            Self::Pool
        }
    }

    fn takes_from_pool(self) -> bool {
        self == Self::Pool
    }

    fn removes_on_release(self) -> bool {
        self == Self::Remove
    }

    fn reaps(
        self,
        holder: &PairHolder,
        gone: impl Fn(&mpx_owner::Owner) -> bool,
        creator_gone: impl FnOnce() -> bool,
    ) -> bool {
        match (self, holder) {
            (_, PairHolder::Owner(owner)) => gone(owner),
            (Self::Remove, PairHolder::Free) => creator_gone(),
            _ => false,
        }
    }

    fn release_pair(self, display: *mut x11::xlib::Display, pointer_id: i32, pointer_name: &str) {
        if self.removes_on_release() {
            if let Err(error) =
                with_server_grabbed(display, |grab| self.retire(grab, pointer_id, pointer_name))
            {
                tracing::warn!(pointer_id, %error, "MPX master pair not removed");
            }
        } else {
            free_master_pair(display, pointer_id);
        }
    }

    fn retire(self, grab: &ServerGrab, pointer_id: i32, pointer_name: &str) -> Result<()> {
        match self {
            Self::Remove => remove_master_pointer(grab, pointer_id, pointer_name),
            Self::Pool => {
                free_master_pair(grab.0, pointer_id);
                Ok(())
            }
        }
    }
}

struct ServerGrab(*mut x11::xlib::Display);

impl Drop for ServerGrab {
    fn drop(&mut self) {
        unsafe {
            x11::xlib::XUngrabServer(self.0);
            x11::xlib::XSync(self.0, 0);
        }
    }
}

// Check the device name under the grab in case the server reused the id.
// Confirm removal by readback with Xlib's process-exiting handler disabled.
fn remove_master_pointer(grab: &ServerGrab, pointer_id: i32, pointer_name: &str) -> Result<()> {
    let display = grab.0;
    let present = || -> Result<bool> {
        Ok(xi2_master_pointers(display)?
            .iter()
            .any(|(id, _, name)| *id == pointer_id && name == pointer_name))
    };
    if !present()? {
        bail!("master pointer {pointer_id} is no longer {pointer_name:?}");
    }
    let mut return_pointer = None;
    let mut return_keyboard = None;
    for (device_id, use_, device_name) in xi2_query_devices(display)? {
        if device_name == "Virtual core pointer" && use_ == x11::xinput2::XIMasterPointer {
            return_pointer = Some(device_id);
        } else if device_name == "Virtual core keyboard" && use_ == x11::xinput2::XIMasterKeyboard {
            return_keyboard = Some(device_id);
        }
    }
    let (Some(return_pointer), Some(return_keyboard)) = (return_pointer, return_keyboard) else {
        bail!("cannot remove MPX master without its virtual core return devices");
    };

    let mut change = x11::xinput2::XIAnyHierarchyChangeInfo::default();
    let rc = unsafe {
        let remove = change.remove();
        (*remove)._type = x11::xinput2::XIRemoveMaster;
        (*remove).deviceid = pointer_id;
        (*remove).return_mode = x11::xinput2::XIAttachToMaster;
        (*remove).return_pointer = return_pointer;
        (*remove).return_keyboard = return_keyboard;
        let previous_handler = x11::xlib::XSetErrorHandler(Some(ignore_x_error));
        let rc = x11::xinput2::XIChangeHierarchy(display, &mut change, 1);
        x11::xlib::XSync(display, 0);
        x11::xlib::XSetErrorHandler(previous_handler);
        rc
    };
    if rc != 0 {
        bail!("XIChangeHierarchy(XIRemoveMaster) failed with status {rc}");
    }
    if present()? {
        bail!("XIRemoveMaster left master pointer {pointer_id} in place");
    }
    Ok(())
}

fn create_uinput_pointer(name: &str) -> Result<VirtualDevice> {
    guarded_uinput_creation(name, |name| {
        let mut keys = AttributeSet::<Key>::new();
        keys.insert(Key::BTN_LEFT);
        keys.insert(Key::BTN_RIGHT);
        keys.insert(Key::BTN_MIDDLE);

        let mut rel_axes = AttributeSet::<RelativeAxisType>::new();
        rel_axes.insert(RelativeAxisType::REL_X);
        rel_axes.insert(RelativeAxisType::REL_Y);
        // REL_WHEEL (vertical) and REL_HWHEEL (horizontal) so the same uinput
        // slave can also drive scroll: libinput turns these into the XI2
        // smooth-scroll events GTK consumes, where synthetic Button4-7
        // XSendEvents are dropped.
        rel_axes.insert(RelativeAxisType::REL_WHEEL);
        rel_axes.insert(RelativeAxisType::REL_HWHEEL);

        Ok(evdev::uinput::VirtualDeviceBuilder::new()?
            .name(name)
            .with_keys(&keys)?
            .with_relative_axes(&rel_axes)?
            .build()?)
    })
}

/// Poll `XIQueryDevice` until the X server has hot-added the uinput device
/// named `device_name` as a slave of kind `use_` (`XISlavePointer` /
/// `XISlaveKeyboard`). udev + xf86-input-libinput do the hotplug on a real
/// Xorg; Xvfb/Xtigervnc never will, which is what the timeout covers.
fn wait_for_slave_id(
    req: Request<'_>,
    display: *mut x11::xlib::Display,
    device_name: &str,
    use_: i32,
    timeout: Duration,
) -> Result<i32> {
    let deadline = req.deadline(timeout);
    loop {
        for (device_id, seen_use, seen_name) in xi2_query_devices(display)? {
            if seen_use == use_ && seen_name == device_name {
                return Ok(device_id);
            }
        }
        if std::time::Instant::now() >= deadline {
            bail!("timed out waiting for X input slave device '{device_name}'");
        }
        req.pause(Duration::from_millis(50));
    }
}

fn attach_slave_to_master(
    display: *mut x11::xlib::Display,
    slave_pointer_id: i32,
    master_pointer_id: i32,
) -> Result<()> {
    let mut change = x11::xinput2::XIAnyHierarchyChangeInfo::default();
    unsafe {
        let attach = change.attach();
        (*attach)._type = x11::xinput2::XIAttachSlave;
        (*attach).deviceid = slave_pointer_id;
        (*attach).new_master = master_pointer_id;
    }
    let rc = unsafe { x11::xinput2::XIChangeHierarchy(display, &mut change, 1) };
    unsafe { x11::xlib::XSync(display, 0) };
    if rc != 0 {
        bail!("XIChangeHierarchy(XIAttachSlave) failed with status {rc}");
    }
    Ok(())
}

fn set_flat_pointer_accel(display: *mut x11::xlib::Display, slave_pointer_id: i32) {
    // Pin libinput's accel profile to flat so relative deltas map 1:1 onto
    // cursor movement — the default adaptive profile rescales small deltas
    // and makes drag endpoints drift off-target by a few pixels.
    // Best-effort: the property only exists under xf86-input-libinput.
    unsafe {
        let prop = x11::xlib::XInternAtom(
            display,
            c"libinput Accel Profile Enabled".as_ptr(),
            x11::xlib::True,
        );
        if prop == 0 {
            return;
        }
        let mut type_ret: x11::xlib::Atom = 0;
        let mut format_ret: std::os::raw::c_int = 0;
        let mut num_items: std::os::raw::c_ulong = 0;
        let mut bytes_after: std::os::raw::c_ulong = 0;
        let mut data: *mut std::os::raw::c_uchar = std::ptr::null_mut();
        let rc = x11::xinput2::XIGetProperty(
            display,
            slave_pointer_id,
            prop,
            0,
            16,
            x11::xlib::False,
            x11::xlib::AnyPropertyType as x11::xlib::Atom,
            &mut type_ret,
            &mut format_ret,
            &mut num_items,
            &mut bytes_after,
            &mut data,
        );
        if rc != x11::xlib::Success as i32 || data.is_null() {
            return;
        }
        // Profile order is (adaptive, flat[, custom]); enable flat only.
        if format_ret == 8 && (2..=8).contains(&num_items) {
            let mut values = vec![0u8; num_items as usize];
            values[1] = 1;
            x11::xinput2::XIChangeProperty(
                display,
                slave_pointer_id,
                prop,
                type_ret,
                8,
                x11::xlib::PropModeReplace,
                values.as_mut_ptr(),
                num_items as std::os::raw::c_int,
            );
            x11::xlib::XSync(display, 0);
        }
        x11::xlib::XFree(data as *mut _);
    }
}

fn warp_master_pointer(
    req: Request<'_>,
    display: *mut x11::xlib::Display,
    ids: MasterPointerIds,
    x: i32,
    y: i32,
) -> Result<()> {
    let root = unsafe { x11::xlib::XDefaultRootWindow(display) };
    let rc = req.admit(|| unsafe {
        x11::xinput2::XIWarpPointer(
            display,
            ids.pointer_id,
            0,
            root,
            0.0,
            0.0,
            0,
            0,
            x as f64,
            y as f64,
        )
    })?;
    // XSync (not XFlush): the button press that follows is emitted through
    // uinput on a separate kernel pipeline, and races ahead of a merely
    // queued warp request. Once XSync returns the server has executed the
    // warp, so the press lands at the warped position.
    unsafe { x11::xlib::XSync(display, 0) };
    if rc != 0 {
        bail!("XIWarpPointer failed with status {rc}");
    }
    Ok(())
}

pub(super) fn xi_mask_len() -> usize {
    (x11::xinput2::XI_LASTEVENT as usize >> 3) + 1
}

/// Look up the XInputExtension major opcode so we can recognise its
/// GenericEvent cookies on the display connection.
fn xinput_opcode(display: *mut x11::xlib::Display) -> Option<std::os::raw::c_int> {
    let name = match CString::new("XInputExtension") {
        Ok(n) => n,
        Err(_) => return None,
    };
    let mut opcode = 0;
    let mut event = 0;
    let mut error = 0;
    let present = unsafe {
        x11::xlib::XQueryExtension(display, name.as_ptr(), &mut opcode, &mut event, &mut error)
    };
    if present != 0 {
        Some(opcode)
    } else {
        None
    }
}

/// Modifier evdev codes the virtual keyboard may hold mid-chord.
const MODIFIER_EVDEV_CODES: [u16; 8] = [42, 54, 29, 97, 56, 100, 125, 126];

#[derive(Default)]
struct MasterInput {
    position: (i32, i32),
    buttons: u8,
    mods: x11::xinput2::XIModifierState,
}

/// A disappeared master cannot be used or returned to the device pool.
fn master_input(display: *mut x11::xlib::Display, pointer_id: i32) -> Option<MasterInput> {
    let root = unsafe { x11::xlib::XDefaultRootWindow(display) };
    let mut root_ret = 0;
    let mut child_ret = 0;
    let (mut rx, mut ry, mut wx, mut wy) = (0f64, 0f64, 0f64, 0f64);
    let mut buttons = x11::xinput2::XIButtonState::default();
    let mut mods = x11::xinput2::XIModifierState::default();
    let mut group = x11::xinput2::XIModifierState::default();
    let prev = unsafe { x11::xlib::XSetErrorHandler(Some(ignore_x_error)) };
    let rc = unsafe {
        x11::xinput2::XIQueryPointer(
            display,
            pointer_id,
            root,
            &mut root_ret,
            &mut child_ret,
            &mut rx,
            &mut ry,
            &mut wx,
            &mut wy,
            &mut buttons,
            &mut mods,
            &mut group,
        )
    };
    unsafe { x11::xlib::XSetErrorHandler(prev) };
    // XI's first byte holds the three buttons we can synthesize.
    let held = if buttons.mask_len > 0 && !buttons.mask.is_null() {
        (unsafe { *buttons.mask }) & 0b1110
    } else {
        0
    };
    if !buttons.mask.is_null() {
        unsafe { x11::xlib::XFree(buttons.mask.cast()) };
    }
    (rc != 0).then(|| MasterInput {
        position: (rx.round() as i32, ry.round() as i32),
        buttons: held,
        mods,
    })
}

/// Release anything the session's virtual master still holds from an earlier
/// aborted action: pointer buttons (a shield replay that timed out returned
/// before the release) and keyboard modifiers (a chord interrupted mid-way).
///
/// A held button is not cosmetic: every key event from the paired virtual
/// keyboard then carries `Button1Mask` (bit 8) in its core `state`, which
/// at-spi2 forwards verbatim and Orca reads as its `ORCA_MODIFIER_MASK`
/// (`1 << 8`) — a plain space becomes "Orca+space" and opens the Screen
/// Reader Preferences.
fn release_stuck_virtual_input(
    cursor_id: &str,
    display: *mut x11::xlib::Display,
    ids: MasterPointerIds,
    pointer: Option<&mut Slave>,
    keyboard: &mut VirtualDevice,
) {
    let mut released = Vec::new();
    let MasterInput { buttons, mods, .. } =
        master_input(display, ids.pointer_id).unwrap_or_default();
    if buttons != 0 {
        if let Some(pointer) = pointer {
            for button in (1u8..=3).filter(|button| buttons & (1 << button) != 0) {
                if emit_button(Request::default(), &mut pointer.device, button, false).is_ok() {
                    released.push(format!("button{button}"));
                }
            }
        }
    }
    if mods.base != 0 {
        let mut any = false;
        for code in MODIFIER_EVDEV_CODES {
            any |= keyboard
                .emit(&[InputEvent::new(EventType::KEY, code, 0)])
                .is_ok();
        }
        if any {
            released.push(format!("modifiers(base=0x{:x})", mods.base));
        }
    }
    if mods.locked != 0 || mods.latched != 0 {
        // A locked/latched modifier on the virtual master (CapsLock leaked
        // from an interrupted chord) would shift every later character.
        unsafe {
            let prev = x11::xlib::XSetErrorHandler(Some(ignore_x_error));
            x11::xlib::XkbLockModifiers(display, ids.keyboard_id as u32, 0xff, 0);
            x11::xlib::XkbLatchModifiers(display, ids.keyboard_id as u32, 0xff, 0);
            x11::xlib::XSetErrorHandler(prev);
        }
        released.push(format!(
            "locked/latched modifiers (0x{:x}/0x{:x})",
            mods.locked, mods.latched
        ));
    }
    if !released.is_empty() {
        unsafe { x11::xlib::XSync(display, 0) };
        tracing::warn!(cursor_id, ?released, "released stuck virtual input state");
        sleep(Duration::from_millis(20));
    }
}

/// Release a device frozen by a synchronous grab; harmless when not frozen.
fn thaw_device(display: *mut x11::xlib::Display, device_id: i32) {
    unsafe {
        let prev = x11::xlib::XSetErrorHandler(Some(ignore_x_error));
        x11::xinput2::XIAllowEvents(
            display,
            device_id,
            x11::xinput2::XIAsyncDevice,
            x11::xlib::CurrentTime,
        );
        x11::xlib::XSync(display, 0);
        x11::xlib::XSetErrorHandler(prev);
    }
}

/// Outcome of requesting persistent X11 activation for `bring_to_front`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PersistentActivation {
    pub previous: Option<u64>,
    pub was_focused: bool,
    pub was_minimized: bool,
}

/// Persistent activation for `bring_to_front`. Like restoration, this uses
/// a private connection and never swaps Xlib's process-wide error handler.
pub fn x11_activate_window_persistent(xid: u64) -> Result<PersistentActivation> {
    let x = focus_guard::X::open()?;
    let target = Window::try_from(xid)?;
    let (prior, was_focused, was_minimized) = x.activate_for_bring_to_front(target);
    x.set_focus(target, InputFocus::PARENT);
    Ok(PersistentActivation {
        previous: prior.map(u64::from),
        was_focused,
        was_minimized,
    })
}

fn button_code(button: u8) -> Result<Key> {
    match button {
        1 => Ok(Key::BTN_LEFT),
        2 => Ok(Key::BTN_MIDDLE),
        3 => Ok(Key::BTN_RIGHT),
        _ => bail!("unsupported button {button} for uinput pointer"),
    }
}

fn emit_button(
    req: Request<'_>,
    device: &mut VirtualDevice,
    button: u8,
    press: bool,
) -> Result<()> {
    let code = button_code(button)?;
    let event = [InputEvent::new(EventType::KEY, code.0, i32::from(press))];
    if press {
        req.send(|| device.emit(&event))?;
    } else {
        device.emit(&event)?;
    }
    Ok(())
}

/// Emit a release for `button` regardless of state; the kernel drops a
/// release for a button that is not held, so this is safe to call on every
/// exit path of a press train or gesture.
fn release_button_best_effort(device: &mut VirtualDevice, button: u8) {
    if let Err(error) = emit_button(Request::default(), device, button, false) {
        tracing::warn!("virtual pointer button {button} release failed: {error:#}");
    }
}

fn emit_relative_motion(
    req: Request<'_>,
    device: &mut VirtualDevice,
    dx: i32,
    dy: i32,
) -> Result<()> {
    let mut events = Vec::with_capacity(2);
    if dx != 0 {
        events.push(InputEvent::new(
            EventType::RELATIVE,
            RelativeAxisType::REL_X.0,
            dx,
        ));
    }
    if dy != 0 {
        events.push(InputEvent::new(
            EventType::RELATIVE,
            RelativeAxisType::REL_Y.0,
            dy,
        ));
    }
    if events.is_empty() {
        return Ok(());
    }
    req.send(|| device.emit(&events))?;
    Ok(())
}

/// Emit one wheel detent on the uinput slave. `horizontal` selects REL_HWHEEL
/// (positive = right) over REL_WHEEL (positive = up); `value` is the signed
/// detent count. libinput translates these into the XI2 scroll events GTK reads.
fn emit_scroll(
    req: Request<'_>,
    device: &mut VirtualDevice,
    horizontal: bool,
    value: i32,
) -> Result<()> {
    let axis = if horizontal {
        RelativeAxisType::REL_HWHEEL
    } else {
        RelativeAxisType::REL_WHEEL
    };
    req.send(|| device.emit(&[InputEvent::new(EventType::RELATIVE, axis.0, value)]))?;
    Ok(())
}

pub fn send_parallel_virtual_pointer_drags(
    req: Request<'_>,
    drags: &[(String, VirtualPointerDrag)],
) -> Result<()> {
    send_parallel_drags(req, drags, Some)
}

pub(crate) fn send_parallel_drags<'a>(
    req: Request<'_>,
    drags: &'a [(String, VirtualPointerDrag)],
    cursor_key: impl Fn(&'a str) -> Option<&'a str>,
) -> Result<()> {
    let Some((first, _)) = drags.first() else {
        return Ok(());
    };
    let mut pool = mpx_op_guard(req, first)?;
    pool.track(req, drags[1..].iter().map(|(id, _)| id.as_str()))?;
    struct ActiveDrag<'a> {
        cursor_id: &'a str,
        ids: MasterPointerIds,
        drag: &'a VirtualPointerDrag,
        path: Polyline<'a, i32>,
        steps: usize,
        step_delay: Duration,
        current_step: usize,
        next_at: std::time::Instant,
        last_x: i32,
        last_y: i32,
    }

    let start_at = std::time::Instant::now() + Duration::from_millis(120);
    let mut active = Vec::with_capacity(drags.len());

    with_virtual_pointer(|display| {
        let result = (|| -> Result<()> {
            for (cursor_id, drag) in drags {
                let (ids, _) = pool.pointer_for(req, display, cursor_id)?;
                let start = *drag.path.first().unwrap_or(&(0, 0));
                active.push(ActiveDrag {
                    cursor_id,
                    ids,
                    drag,
                    path: Polyline::new(&drag.path)?,
                    steps: drag.steps.max(1),
                    step_delay: Duration::from_millis(drag.duration_ms / drag.steps.max(1) as u64),
                    current_step: 0,
                    next_at: start_at,
                    last_x: start.0,
                    last_y: start.1,
                });
            }

            let now = std::time::Instant::now();
            if start_at > now {
                req.pause(start_at - now);
            }

            // Press each drag straight from its virtual master (see
            // `send_virtual_pointer_click` for why there is no XI2 shield grab:
            // on this server the grab-and-replay swallowed the press). The press
            // point must not be covered by another toplevel.
            let probe = probe_after_sync(display)?;
            for item in &active {
                let start = *item.drag.path.first().unwrap_or(&(0, 0));
                check_point(&probe, item.drag.target_window, start.0, start.1)?;
                thaw_device(display, item.ids.pointer_id);
                warp_master_pointer(req, display, item.ids, start.0, start.1)?;
                emit_button(req, pool.pointer(item.cursor_id)?, item.drag.button, true)?;
            }
            req.pause(Duration::from_millis(40));

            while active.iter().any(|item| item.current_step < item.steps) {
                let now = std::time::Instant::now();
                let mut advanced = false;
                let mut next_deadline = None;

                for item in &mut active {
                    if item.current_step >= item.steps {
                        continue;
                    }
                    if now >= item.next_at {
                        item.current_step += 1;
                        let t = item.current_step as f64 / item.steps as f64;
                        let (ix, iy) = item.path.pixel(t);
                        let dx = ix - item.last_x;
                        let dy = iy - item.last_y;
                        if dx != 0 || dy != 0 {
                            emit_relative_motion(req, pool.pointer(item.cursor_id)?, dx, dy)?;
                            snap_cursor(cursor_key(item.cursor_id), ix, iy);
                        }
                        item.last_x = ix;
                        item.last_y = iy;
                        item.next_at = now + item.step_delay;
                        advanced = true;
                    }
                    if item.current_step < item.steps {
                        next_deadline = Some(match next_deadline {
                            Some(deadline) => std::cmp::min(deadline, item.next_at),
                            None => item.next_at,
                        });
                    }
                }

                if !advanced {
                    if let Some(deadline) = next_deadline {
                        let now = std::time::Instant::now();
                        if deadline > now {
                            req.pause(deadline - now);
                        }
                    }
                }
            }

            for item in &active {
                emit_button(req, pool.pointer(item.cursor_id)?, item.drag.button, false)?;
            }
            Ok(())
        })();
        // Whatever happened above, no virtual master may keep a button held
        // (a stuck Button1 poisons the core modifier state for later chords).
        for (cursor_id, drag) in drags {
            if let Ok(device) = pool.pointer(cursor_id) {
                release_button_best_effort(device, drag.button);
            }
        }
        result
    })
}

fn snap_cursor(id: Option<&str>, x: i32, y: i32) {
    if let Some(id) = id {
        OVERLAY.send(
            id,
            OverlayCommand::SnapTo {
                x: x.into(),
                y: y.into(),
            },
        );
    }
}

/// A discrete no-focus-steal pointer click driven through the same real-input
/// pipeline as [`send_parallel_virtual_pointer_drags`] — MPX master pointer +
/// uinput slave — reduced to a press/release (or a short press/release train
/// for `count` > 1) at one screen point.
///
/// This is what lands **right / middle / double** clicks (and any left click
/// the AT-SPI path can't actuate) on XInput2 toolkits: GTK3/4, VCL, Qt and
/// Chromium silently drop synthetic `XSendEvent` pointer events, so those
/// clicks are otherwise no-ops. Coordinates are screen-absolute;
/// `target_window` is the X11 toplevel the caller means to hit. The press is
/// delivered straight from the virtual master: no XI2 shield grab. On GNOME
/// (mutter) the click-to-focus passive grab is installed for the Virtual Core
/// Pointer only, so a second master's press never activates the window; the
/// grab-and-replay "shield" that was meant to hide the press from the WM
/// instead swallowed it on this server (the replayed press never reached the
/// application) and left the device frozen. Focus is still saved and restored
/// around the click for WMs that do grab every master device. `button` is an
/// X button number (1=left, 2=middle, 3=right); `count` >= 1 (2 = double-click).
#[derive(Clone, Debug)]
pub struct VirtualPointerClick {
    pub target_window: u64,
    pub x: i32,
    pub y: i32,
    pub button: u8,
    pub count: usize,
}

/// The screen point the caller aimed at is covered by another toplevel, so a
/// real pointer press there would land on the covering window, not the
/// target. Refused before any input is sent.
#[derive(Debug, Clone)]
pub struct TargetOccluded {
    pub target_window: u64,
    pub covering_window: u64,
    pub covering_title: String,
    pub covering_pid: Option<u32>,
    pub x: i32,
    pub y: i32,
}

impl std::fmt::Display for TargetOccluded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "screen point ({}, {}) over window {} is covered by window {}{}{}; a real pointer \
             press there would land on the covering window",
            self.x,
            self.y,
            self.target_window,
            self.covering_window,
            if self.covering_title.is_empty() {
                String::new()
            } else {
                format!(" \"{}\"", self.covering_title)
            },
            self.covering_pid
                .map(|pid| format!(" (pid {pid})"))
                .unwrap_or_default(),
        )
    }
}
impl std::error::Error for TargetOccluded {}

/// A mapped override-redirect toplevel: a popup menu, popover, combo list
/// or tooltip. The WM does not manage it, so it is absent from
/// `list_windows`; the pointer tools name it so a caller can walk it with
/// `get_window_state(pid, window_id=<window>)`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PopupWindow {
    pub window: u64,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub title: String,
    pub pid: Option<u32>,
}

impl PopupWindow {
    /// `popup window 12345678 "Edit" (220x340 at 410,220)`.
    pub fn describe(&self) -> String {
        format!(
            "popup window {}{} ({}x{} at {},{})",
            self.window,
            if self.title.is_empty() {
                String::new()
            } else {
                format!(" \"{}\"", self.title)
            },
            self.width,
            self.height,
            self.x,
            self.y
        )
    }
}

/// The caller's window-local point does not lie inside the window: a
/// coordinate-frame mistake (screen pixels passed as window pixels, or the
/// wrong window_id), refused before any input is sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PointOutsideWindow {
    pub target_window: u64,
    pub screen_x: i32,
    pub screen_y: i32,
    pub window_x: i32,
    pub window_y: i32,
    /// Screen-space `(x, y, width, height)` of the window.
    pub bounds: (i32, i32, u32, u32),
}

impl std::fmt::Display for PointOutsideWindow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (bx, by, bw, bh) = self.bounds;
        write!(
            f,
            "window-local point ({}, {}) of window {} resolves to screen ({}, {}), outside \
             the window's bounds (x={bx}, y={by}, {bw}x{bh}); no input was sent",
            self.window_x, self.window_y, self.target_window, self.screen_x, self.screen_y
        )
    }
}
impl std::error::Error for PointOutsideWindow {}

fn bounds_contain(bounds: (i32, i32, u32, u32), x: i32, y: i32) -> bool {
    let (bx, by, bw, bh) = bounds;
    x >= bx && y >= by && x < bx.saturating_add(bw as i32) && y < by.saturating_add(bh as i32)
}

/// Order pending virtual-pointer operations before sampling the same
/// desktop with the shared, pipelined x11rb reader.
fn probe_after_sync(display: *mut x11::xlib::Display) -> Result<focus_guard::X> {
    unsafe { x11::xlib::XSync(display, 0) };
    focus_guard::X::open()
}

// The direct child is the WM frame or an unmanaged popup.
fn root_child_at(probe: &focus_guard::X, x: i32, y: i32) -> Result<Window> {
    Ok(probe
        .conn
        .translate_coordinates(probe.root, probe.root, x.try_into()?, y.try_into()?)?
        .reply()?
        .child)
}

/// The mapped override-redirect popup under the screen point, if any.
pub fn popup_under_screen_point(x: i32, y: i32) -> Option<PopupWindow> {
    let probe = focus_guard::X::open().ok()?;
    let child = root_child_at(&probe, x, y).ok()?;
    if child == x11rb::NONE {
        return None;
    }
    probe.popup_info(child.into())
}

/// Mapped popups on the screen right now (bottom to top), for a caller that
/// wants "the menu that is open" without a window id.
pub fn mapped_popup_windows() -> Vec<PopupWindow> {
    focus_guard::X::open()
        .map(|x| x.popup_windows())
        .unwrap_or_default()
}

/// The topmost mapped override-redirect popup that `pid` owns (a Qt combo
/// list or completer, a GTK/VCL menu) — the toolkit behind it holds an
/// active keyboard grab that makes the X server drop core key events from
/// any *other* master keyboard aimed at that client (`IsInterferingGrab`),
/// so the virtual master keyboard route is silently lost while it is up.
/// Tooltips / notifications are not grabs and do not count.
pub fn popup_of_pid(pid: u32) -> Option<PopupWindow> {
    let x = focus_guard::X::open().ok()?;
    x.popup_windows()
        .into_iter()
        .rev()
        .find(|p| p.pid == Some(pid) && !x.passive_popup(p.window as Window))
}

/// Follow native parents only. A transient relationship does not prove
/// ownership of the window holding a keyboard grab.
pub fn core_focus_owner_pid() -> Option<u32> {
    let x = focus_guard::X::open().ok()?;
    let focus = x.core_focus().0;
    (focus > 1 && focus != x.root)
        .then(|| x.owning_pid(focus))
        .flatten()
}

/// A popup of the target pid holds the keyboard grab and the core focus is
/// not the target's, so no route reaches the target without stealing input
/// from the focused application; refused before any key was sent.
#[derive(Debug, Clone)]
pub struct PopupKeyboardGrab {
    pub pid: u32,
    pub popup: PopupWindow,
    pub focus_owner: Option<u32>,
}

impl std::fmt::Display for PopupKeyboardGrab {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "pid {} has {} open, which holds a keyboard grab that drops keys from the virtual \
             keyboard, and the core focus belongs to {}; no key was sent",
            self.pid,
            self.popup.describe(),
            match self.focus_owner {
                Some(pid) => format!("pid {pid}"),
                None => "no window".to_owned(),
            }
        )
    }
}
impl std::error::Error for PopupKeyboardGrab {}

/// Keys for a target whose own popup (`popup`) holds the keyboard grab: the
/// X server routes the *core* keyboard to the grab holder, which is the
/// target itself, so XTest on the core keyboard reaches it without any
/// focus change. Refused (`PopupKeyboardGrab`) when the core focus belongs to
/// another pid: then a missing grab would send the keys elsewhere.
pub fn send_keys_under_popup_grab(
    pid: u32,
    popup: PopupWindow,
    send: impl FnOnce() -> Result<()>,
) -> Result<KeyboardDeliveryReport> {
    let focus_owner = core_focus_owner_pid();
    if focus_owner != Some(pid) {
        return Err(PopupKeyboardGrab {
            pid,
            popup,
            focus_owner,
        }
        .into());
    }
    send()?;
    Ok(KeyboardDeliveryReport {
        virtual_focus_held: true,
        delivery_confirmed: true,
        skipped_characters: Vec::new(),
        grab_popup: Some(popup),
    })
}

/// Cheap post-checks a real-pointer action can make without touching the
/// application: which windows appeared, and whether the screen region around the action point changed.
#[derive(Clone, Debug, Default)]
pub struct PointerEffect {
    /// Percentage of pixels (0..100) that changed in a bounded region around
    /// the action point, comparing right before the press with ~250 ms after
    /// the release; `None` when the capture failed.
    pub region_diff_pct: Option<f64>,
    /// Real screen point the pointer acted at.
    pub x: i32,
    pub y: i32,
    /// The point was under another window of the target's own pid (its
    /// dialog over its main window) and the press went to that window.
    pub retargeted_to: Option<SameAppCover>,
    /// Mapped override-redirect toplevels (menus, popovers, combo lists,
    /// tooltips) that appeared between the press and the post-check. A
    /// context menu opening is a window change the contract accepts as
    /// evidence of a landed click.
    pub popups: Vec<PopupWindow>,
    /// A toplevel of ANOTHER pid under the action point (a drop target, the
    /// window a drag ended on): what it did during the action.
    pub foreign_window: Option<ForeignWindowEffect>,
}

/// What a toplevel of another pid under the action point did during the
/// action: its title before/after and the windows its pid mapped meanwhile.
/// The focus guard only watches the target pid, so a file dropped onto VLC
/// (auto-played, title changed) would otherwise be invisible.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ForeignWindowEffect {
    pub window: u64,
    pub pid: u32,
    pub title_before: String,
    pub title_after: String,
    pub new_windows: Vec<(u64, String)>,
}

impl ForeignWindowEffect {
    pub fn changed(&self) -> bool {
        self.title_before != self.title_after || !self.new_windows.is_empty()
    }

    /// One sentence for the tool text.
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        if self.title_before != self.title_after {
            parts.push(format!(
                "its title changed from \"{}\" to \"{}\"",
                self.title_before, self.title_after
            ));
        }
        if !self.new_windows.is_empty() {
            parts.push(format!(
                "it opened {}",
                self.new_windows
                    .iter()
                    .map(|(id, title)| format!("window {id} \"{title}\""))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        format!(
            "The point was over window {} of another application (pid {}); {}.",
            self.window,
            self.pid,
            if parts.is_empty() {
                "it did not visibly react (title unchanged, no new window)".to_owned()
            } else {
                parts.join(" and ")
            }
        )
    }
}

/// The topmost managed toplevel under the screen point that belongs to a
/// pid other than `target_pid`, with that pid's toplevels at this moment.
fn foreign_toplevel_under(
    target_pid: Option<u32>,
    x: i32,
    y: i32,
) -> Option<(crate::x11::WindowInfo, Vec<u64>)> {
    let windows = crate::x11::list_windows(None);
    let hit = windows
        .iter()
        .rev()
        .find(|w| {
            w.is_on_screen
                && w.width > 0
                && w.height > 0
                && x >= w.x
                && y >= w.y
                && x < w.x + w.width as i32
                && y < w.y + w.height as i32
        })?
        .clone();
    let pid = hit.pid?;
    if target_pid == Some(pid) {
        return None;
    }
    let owned = windows
        .iter()
        .filter(|w| w.pid == Some(pid))
        .map(|w| w.xid)
        .collect();
    Some((hit, owned))
}

/// Re-read the foreign toplevel after the action.
fn foreign_window_effect(
    before: Option<(crate::x11::WindowInfo, Vec<u64>)>,
) -> Option<ForeignWindowEffect> {
    let (hit, owned) = before?;
    let pid = hit.pid?;
    let title_after = crate::x11::window_info(hit.xid)
        .map(|w| w.title)
        .unwrap_or_default();
    let new_windows = crate::x11::list_windows(Some(pid))
        .into_iter()
        .filter(|w| !owned.contains(&w.xid) && w.is_on_screen)
        .map(|w| (w.xid, w.title))
        .collect();
    Some(ForeignWindowEffect {
        window: hit.xid,
        pid,
        title_before: hit.title,
        title_after,
        new_windows,
    })
}

impl PointerEffect {
    /// A region that changed more than this has plainly reacted to the click
    /// (a menu, a caret, a selection, a pressed button). Below it the click
    /// may still have landed without a visible reaction.
    pub const LANDED_THRESHOLD_PCT: f64 = 0.4;

    pub fn landed(&self) -> bool {
        !self.popups.is_empty()
            || self
                .region_diff_pct
                .is_some_and(|pct| pct >= Self::LANDED_THRESHOLD_PCT)
    }
}

/// Mapped override-redirect children of the root window: popup menus and
/// popovers, but also tooltips and the agent-cursor overlay, so only the
/// *new* ones across an action are meaningful (see [`mapped_popups`]).
fn new_popups(before: &[PopupWindow], after: Vec<PopupWindow>) -> Vec<PopupWindow> {
    after
        .into_iter()
        .filter(|popup| !before.iter().any(|old| old.window == popup.window))
        .collect()
}

/// Debug overrides for the multi-click cadence (milliseconds), read once.
fn click_cadence() -> (u64, u64) {
    fn env_ms(name: &str, default: u64) -> u64 {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    }
    (
        env_ms("CUA_MPX_PRESS_MS", 12),
        env_ms("CUA_MPX_CLICK_GAP_MS", 35),
    )
}

/// Half-size of the square screen region compared around the action point.
const EFFECT_REGION_HALF: i32 = 120;
/// Half-size of the central square masked out of the comparison: the agent
/// cursor overlay pulses there and would count as a change.
const EFFECT_MASK_HALF: i32 = 32;
/// Maximum readback delay for a target without a visible reaction.
const EFFECT_LIMIT: Duration = Duration::from_millis(250);

/// Raw ZPixmap bytes of a root-window region (clamped to the screen).
fn root_region_pixels(cx: i32, cy: i32) -> Option<(Vec<u8>, usize, usize)> {
    let (conn, screen_num) = RustConnection::connect(None).ok()?;
    let screen = &conn.setup().roots[screen_num];
    let sw = i32::from(screen.width_in_pixels);
    let sh = i32::from(screen.height_in_pixels);
    let x0 = (cx - EFFECT_REGION_HALF).clamp(0, sw.max(1) - 1);
    let y0 = (cy - EFFECT_REGION_HALF).clamp(0, sh.max(1) - 1);
    let x1 = (cx + EFFECT_REGION_HALF).clamp(x0 + 1, sw);
    let y1 = (cy + EFFECT_REGION_HALF).clamp(y0 + 1, sh);
    let (w, h) = ((x1 - x0) as usize, (y1 - y0) as usize);
    let reply = conn
        .get_image(
            ImageFormat::Z_PIXMAP,
            screen.root,
            x0 as i16,
            y0 as i16,
            w as u16,
            h as u16,
            u32::MAX,
        )
        .ok()?
        .reply()
        .ok()?;
    if reply.depth < 24 || reply.data.len() < w * h * 4 {
        return None;
    }
    Some((reply.data, w, h))
}

/// Percentage of pixels outside the central mask whose 8-bit channels differ
/// by more than a small tolerance between two captures of the same region.
pub(crate) fn region_diff_pct(
    before: &(Vec<u8>, usize, usize),
    after: &(Vec<u8>, usize, usize),
) -> Option<f64> {
    let (a, w, h) = before;
    let (b, w2, h2) = after;
    if w != w2 || h != h2 || a.len() != b.len() || *w == 0 || *h == 0 {
        return None;
    }
    let (cx, cy) = (*w as i32 / 2, *h as i32 / 2);
    let mut changed = 0usize;
    let mut counted = 0usize;
    for y in 0..*h {
        for x in 0..*w {
            if (x as i32 - cx).abs() <= EFFECT_MASK_HALF
                && (y as i32 - cy).abs() <= EFFECT_MASK_HALF
            {
                continue;
            }
            counted += 1;
            let i = (y * w + x) * 4;
            let differs = (0..3).any(|c| {
                let pa = i32::from(a[i + c]);
                let pb = i32::from(b[i + c]);
                (pa - pb).abs() > 24
            });
            if differs {
                changed += 1;
            }
        }
    }
    (counted > 0).then(|| 100.0 * changed as f64 / counted as f64)
}

fn root_frame(probe: &focus_guard::X, mut id: Window) -> Result<Window> {
    for _ in 0..64 {
        let parent = probe.conn.query_tree(id)?.reply()?.parent;
        if parent == probe.root {
            return Ok(id);
        }
        id = parent;
    }
    bail!("target window has no visible root frame")
}

/// Every virtual press checks the same bounds and covering WM frame.
/// A same-app dialog is reported as a retarget. Foreign frames, missing
/// targets and outside points return errors before pressing the button.
fn check_point(
    probe: &focus_guard::X,
    window: u64,
    x: i32,
    y: i32,
) -> Result<Option<SameAppCover>> {
    let target = Window::try_from(window)?;
    let c = &probe.conn;
    let geometry = c.get_geometry(target)?;
    let origin = c.translate_coordinates(target, probe.root, 0, 0)?;
    let attributes = c.get_window_attributes(target)?;
    let g = geometry.reply()?;
    let pos = origin.reply()?;
    if !pos.same_screen || attributes.reply()?.map_state != MapState::VIEWABLE {
        bail!("target window {window} is not mapped on this screen");
    }
    let bounds = (
        pos.dst_x.into(),
        pos.dst_y.into(),
        g.width.into(),
        g.height.into(),
    );
    if !bounds_contain(bounds, x, y) {
        return Err(PointOutsideWindow {
            target_window: window,
            screen_x: x,
            screen_y: y,
            window_x: x.saturating_sub(bounds.0),
            window_y: y.saturating_sub(bounds.1),
            bounds,
        }
        .into());
    }
    let under = root_child_at(probe, x, y)?;
    if under == x11rb::NONE {
        bail!("no window under ({x}, {y}) on this screen");
    }
    if under == root_frame(probe, target)? || crate::overlay::is_x11_overlay_window(under) {
        return Ok(None);
    }
    let child = probe.child_owner(under);
    let covering_pid = probe
        .window_pid(under)
        .or_else(|| child.map(|(_, pid)| pid));
    let target_pid = probe.window_pid(target);
    // An unmanaged menu may hold the grab without publishing an owner.
    // Don't let a known foreign popup masquerade as the target's menu.
    if c.get_window_attributes(under)?.reply()?.override_redirect
        && !matches!((covering_pid, target_pid), (Some(a), Some(b)) if a != b)
    {
        return Ok(None);
    }
    let title = probe.title_or_child(under);
    if covering_pid.is_some() && covering_pid == target_pid {
        return Ok(Some(SameAppCover {
            window: child.map_or(under, |(id, _)| id).into(),
            title,
        }));
    }
    Err(TargetOccluded {
        target_window: window,
        covering_window: under.into(),
        covering_title: title,
        covering_pid,
        x,
        y,
    }
    .into())
}

/// The target application's own window that received a press aimed at a
/// point of another of its windows (its dialog over its main window).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SameAppCover {
    /// Client window id (the `list_windows` id, not the WM frame).
    pub window: u64,
    pub title: String,
}

fn before_release() -> Option<cua_driver_core::desktop_state::DesktopSnapshot> {
    use cua_driver_core::desktop_state::{desktop, DesktopMode};
    (!DesktopMode::foreground()).then(|| desktop().snapshot())
}

fn wait_for_pointer_effect(
    req: Request<'_>,
    release: Option<cua_driver_core::desktop_state::DesktopSnapshot>,
) {
    use cua_driver_core::desktop_state::{desktop, Dispatch};
    let Some(release) = release else { return };
    let end = req.deadline(EFFECT_LIMIT);
    let target = Dispatch::current().target();
    desktop().until(end, |_| {
        desktop().reaction_since(release, target, end).then_some(())
    });
}

/// What the screen showed before a pointer action, for its result.
struct PointerObservation<'a> {
    probe: &'a focus_guard::X,
    point: (i32, i32),
    popups: Vec<PopupWindow>,
    foreign: Option<(crate::x11::WindowInfo, Vec<u64>)>,
    pixels: Option<(Vec<u8>, usize, usize)>,
}

impl<'a> PointerObservation<'a> {
    fn read(
        display: *mut x11::xlib::Display,
        probe: &'a focus_guard::X,
        target: Option<u64>,
        (x, y): (i32, i32),
    ) -> Self {
        unsafe { x11::xlib::XSync(display, 0) };
        Self {
            probe,
            point: (x, y),
            popups: probe.popup_windows(),
            foreign: target.and_then(|id| foreign_toplevel_under(crate::x11::window_pid(id), x, y)),
            pixels: root_region_pixels(x, y),
        }
    }

    fn finish(self, display: *mut x11::xlib::Display) -> PointerEffect {
        unsafe { x11::xlib::XSync(display, 0) };
        let (x, y) = self.point;
        let before = self.pixels;
        let after = root_region_pixels(x, y);
        let popups = new_popups(&self.popups, self.probe.popup_windows());
        let foreign_window = foreign_window_effect(self.foreign);
        PointerEffect {
            region_diff_pct: match (before, after) {
                (Some(b), Some(a)) => region_diff_pct(&b, &a),
                _ => None,
            },
            x,
            y,
            retargeted_to: None,
            popups,
            foreign_window,
        }
    }
}

/// Land a discrete click via the MPX real-input pipeline (see
/// [`VirtualPointerClick`]). Refuses with [`TargetOccluded`] when another
/// toplevel covers the point. Returns the post-checks the tool reports.
pub fn send_virtual_pointer_click(
    req: Request<'_>,
    cursor_id: &str,
    click: &VirtualPointerClick,
) -> Result<PointerEffect> {
    let mut pool = mpx_op_guard(req, cursor_id)?;
    with_virtual_pointer(|display| {
        let probe = probe_after_sync(display)?;
        let retargeted_to = check_point(&probe, click.target_window, click.x, click.y)?;
        let (ids, device) = pool.pointer_for(req, display, cursor_id)?;
        let count = click.count.max(1);
        // A device left frozen by an earlier synchronous grab (a WM that never
        // replayed) would queue this press forever.
        thaw_device(display, ids.pointer_id);
        warp_master_pointer(req, display, ids, click.x, click.y)?;
        let before = PointerObservation::read(
            display,
            &probe,
            Some(click.target_window),
            (click.x, click.y),
        );
        let (press_ms, gap_ms) = click_cadence();
        let train = (|| -> Result<_> {
            let mut release = None;
            for i in 0..count {
                emit_button(req, device, click.button, true)?;
                // A real press and release are separate evdev frames; give
                // the toolkit a press it can see before the release lands.
                req.pause(Duration::from_millis(press_ms));
                release = before_release();
                emit_button(req, device, click.button, false)?;
                // Multi-click cadence: keep press→press well under the toolkit
                // double-click threshold (GTK default 250 ms) so count=2 lands
                // as a real double-click, not two singles.
                if count > 1 && i + 1 < count {
                    req.pause(Duration::from_millis(gap_ms));
                }
            }
            Ok(release)
        })();
        // Never leave the button held: a stuck Button1 on the virtual master
        // sets bit 8 of the core modifier state (Orca's modifier), so every
        // later virtual-keyboard chord would open Orca's preferences.
        release_button_best_effort(device, click.button);
        wait_for_pointer_effect(req, train?);
        let mut effect = before.finish(display);
        effect.retargeted_to = retargeted_to;
        let target_pid = if effect.popups.is_empty() {
            None
        } else {
            probe.popup_owner(click.target_window as Window)
        };
        pool.track_click_popups(
            cursor_id,
            effect
                .popups
                .iter()
                .filter(|popup| popup.pid.is_some() && popup.pid == target_pid)
                .map(|popup| popup.window),
        );
        Ok(effect)
    })
}

/// One held drag on the session's virtual master pointer: press at
/// `path[0]`, glide through the waypoints, release at the end. Same delivery
/// rules as [`send_virtual_pointer_click`] (no shield grab, occlusion refusal
/// at the press point, focus saved and restored).
pub fn send_virtual_pointer_drag(
    req: Request<'_>,
    cursor_id: &str,
    drag: &VirtualPointerDrag,
) -> Result<PointerEffect> {
    let mut pool = mpx_op_guard(req, cursor_id)?;
    let cursor = cua_driver_core::desktop_state::Dispatch::draw_cursor().then_some(cursor_id);
    with_virtual_pointer(|display| {
        if drag.path.len() < 2 {
            bail!("drag path needs at least 2 points");
        }
        let start = drag.path[0];
        let end = drag.path[drag.path.len() - 1];
        let probe = probe_after_sync(display)?;
        let retargeted_to = check_point(&probe, drag.target_window, start.0, start.1)?;
        let (ids, device) = pool.pointer_for(req, display, cursor_id)?;
        let exact: Vec<(f64, f64)> = drag
            .path
            .iter()
            .map(|&(x, y)| (f64::from(x), f64::from(y)))
            .collect();
        let path = DragPath::through(exact, drag.steps);
        let step_delay = path.pause(Duration::from_millis(drag.duration_ms));
        thaw_device(display, ids.pointer_id);
        warp_master_pointer(req, display, ids, start.0, start.1)?;
        let before = PointerObservation::read(display, &probe, Some(drag.target_window), end);
        let gesture = (|| -> Result<_> {
            emit_button(req, device, drag.button, true)?;
            // Let the toolkit register the press (and arm its drag threshold)
            // before the first motion.
            req.pause(Duration::from_millis(40));
            let (mut last_x, mut last_y) = start;
            for (x, y) in path.points() {
                let (ix, iy) = (x.round() as i32, y.round() as i32);
                let (dx, dy) = (ix - last_x, iy - last_y);
                if dx != 0 || dy != 0 {
                    emit_relative_motion(req, device, dx, dy)?;
                    snap_cursor(cursor, ix, iy);
                }
                last_x = ix;
                last_y = iy;
                if !step_delay.is_zero() {
                    req.pause(step_delay);
                }
            }
            // Relative motion accumulates libinput rounding; pin the release
            // to the exact end point before letting go.
            warp_master_pointer(req, display, ids, end.0, end.1)?;
            req.pause(Duration::from_millis(20));

            let release = before_release();
            emit_button(req, device, drag.button, false)?;
            Ok(release)
        })();
        // Release on every exit path (see `send_virtual_pointer_click`).
        release_button_best_effort(device, drag.button);
        wait_for_pointer_effect(req, gesture?);
        let mut effect = before.finish(display);
        effect.retargeted_to = retargeted_to;
        Ok(effect)
    })
}

/// A discrete no-focus-steal scroll driven through the MPX master pointer +
/// uinput slave. Unlike a click it needs no shield grab: WMs don't focus on
/// wheel input, and libinput turns the emitted REL_WHEEL/REL_HWHEEL detents into
/// the XI2 smooth-scroll events GTK consumes — where synthetic Button4-7
/// `XSendEvent`s are dropped. `x`,`y` are the screen point to scroll over (the
/// scroll lands on whatever window owns that pixel under our master pointer);
/// `ticks` is a signed detent count (+up / +right per evdev convention).
#[derive(Clone, Debug)]
pub struct VirtualPointerScroll {
    pub target_window: u64,
    pub x: i32,
    pub y: i32,
    pub horizontal: bool,
    pub ticks: i32,
}

/// Land a discrete scroll via the MPX real-input pipeline (see
/// [`VirtualPointerScroll`]). Warps the dedicated master pointer over the target
/// point, then emits `|ticks|` wheel detents on the uinput slave. Focus is restored on exit.
pub fn send_virtual_pointer_scroll(
    req: Request<'_>,
    cursor_id: &str,
    scroll: &VirtualPointerScroll,
) -> Result<()> {
    let mut pool = mpx_op_guard(req, cursor_id)?;
    with_virtual_pointer(|display| {
        let (ids, device) = pool.pointer_for(req, display, cursor_id)?;

        warp_master_pointer(req, display, ids, scroll.x, scroll.y)?;
        let detents = scroll.ticks.unsigned_abs() as usize;
        if detents == 0 {
            return Ok(());
        }
        prime_scroll_slave(req, display, ids, device, scroll.x, scroll.y);
        settle_pointer_enter(scroll.target_window);
        let unit = if scroll.ticks >= 0 { 1 } else { -1 };
        for _ in 0..detents {
            emit_scroll(req, device, scroll.horizontal, unit)?;
            req.pause(DEFAULT_SCROLL_TICK_GAP);
        }
        Ok(())
    })
}

/// The motion of one master pointer, reported by the server as it moves it.
/// Empty when the server refuses the selection.
struct PointerMotion(Option<RustConnection>);

impl PointerMotion {
    /// Pause between two looks at a pointer whose motion cannot be watched.
    const UNFED: Duration = Duration::from_millis(2);
    /// Longest trust in the reports of one that is watched.
    const MISSED: Duration = Duration::from_millis(50);

    /// Only motion after this call is reported.
    fn watch(display: Option<&str>, pointer_id: i32) -> Self {
        use x11rb::protocol::xinput::{ConnectionExt as _, EventMask, XIEventMask};
        let connect = || {
            let (conn, screen) = RustConnection::connect(display).ok()?;
            // Raw events reach a root selection whatever window has the pointer.
            conn.xinput_xi_query_version(2, 2).ok()?.reply().ok()?;
            let motion = EventMask {
                deviceid: u16::try_from(pointer_id).ok()?,
                mask: vec![XIEventMask::RAW_MOTION],
            };
            let root = conn.setup().roots[screen].root;
            let selected = conn.xinput_xi_select_events(root, &[motion]).ok()?;
            selected.check().ok()?;
            Some(conn)
        };
        Self(connect())
    }

    /// Wait for one report not waited for before, for at most `left`.
    fn pause(&self, left: Duration) {
        let Some(conn) = &self.0 else {
            return sleep(Self::UNFED.min(left));
        };
        let until = Instant::now() + Self::MISSED.min(left);
        while let Some(event) = event_before(conn, until) {
            if matches!(event, x11rb::protocol::Event::XinputRawMotion(_)) {
                return;
            }
        }
        // A lost connection answers at once.
        sleep(Self::UNFED.min(until.saturating_duration_since(Instant::now())));
    }
}

/// Emit a relative step on the uinput slave and wait until the server has
/// moved the master to `expect`. `motion` watches that master.
fn step_and_confirm(
    req: Request<'_>,
    display: *mut x11::xlib::Display,
    ids: MasterPointerIds,
    device: &mut VirtualDevice,
    motion: &PointerMotion,
    dx: i32,
    expect: (i32, i32),
) -> bool {
    if emit_relative_motion(req, device, dx, 0).is_err() {
        return false;
    }
    cua_driver_core::pacing::await_until(
        Duration::from_millis(300),
        |left| motion.pause(left),
        || {
            master_input(display, ids.pointer_id)
                .is_some_and(|state| state.position == expect)
                .then_some(())
        },
    )
    .is_some()
}

/// Make the uinput slave the master's last-used device before the first
/// wheel detent.
///
/// After `XIWarpPointer` the first detent arrives as a slave switch (Qt's
/// input log shows a valuator re-read ahead of every scroll, not only the
/// first): the server sends a `DeviceChanged(SlaveSwitch)` first, and Qt
/// answers it by re-reading the slave's scroll valuators with a synchronous
/// `XIQueryDevice`. When that
/// query runs after the server already applied the next detents, Qt takes the
/// post-scroll value as its baseline and the detents cancel out: 3 down moved
/// a Qt list 0 rows (trycua/cua#7369, Qt 5.15 and 6.4 on Xorg). A one-pixel
/// step and back on the slave makes the switch happen now, with nothing to
/// lose; [`settle_pointer_enter`] then waits until the target has handled it.
fn prime_scroll_slave(
    req: Request<'_>,
    display: *mut x11::xlib::Display,
    ids: MasterPointerIds,
    device: &mut VirtualDevice,
    x: i32,
    y: i32,
) {
    let step = if x > 0 { -1 } else { 1 };
    let motion = PointerMotion::watch(None, ids.pointer_id);
    if step_and_confirm(req, display, ids, device, &motion, step, (x + step, y)) {
        step_and_confirm(req, display, ids, device, &motion, -step, (x, y));
    }
}

/// Wait until the target has handled the events the warp and the slave
/// switch just caused.
///
/// Qt re-reads its scroll devices' valuators (a synchronous `XIQueryDevice`)
/// when a pointer enters one of its windows and on a slave switch, because
/// the valuator may have moved elsewhere. A wheel detent the server applied
/// before that re-read is folded into Qt's baseline, so it is lost, and the
/// detents read against the later baseline scroll the wrong way: 3 down moved
/// a Qt list 0 or 2 detents (trycua/cua#7369). A `_NET_WM_PING` sent now sits
/// behind those events in the target's queue, so its answer means the re-read
/// is done and every detent from here on counts.
fn settle_pointer_enter(target_window: u64) {
    let Ok((conn, _)) = RustConnection::connect(None) else {
        return;
    };
    let Ok(window) = Window::try_from(target_window) else {
        return;
    };
    if sync_client(&conn, Some(window)) != ClientSync::Confirmed {
        // No ping support or no answer: give the app's event loop a moment.
        sleep(Duration::from_millis(60));
    }
}

unsafe extern "C" fn ignore_x_error(
    _display: *mut x11::xlib::Display,
    _event: *mut x11::xlib::XErrorEvent,
) -> std::os::raw::c_int {
    0
}

#[derive(Clone, Copy, Debug, Default)]
struct EventTarget {
    window: Window,
    local_x: i16,
    local_y: i16,
    root_x: i16,
    root_y: i16,
}

impl EventTarget {
    fn button(
        self,
        root: Window,
        button: u8,
        state: KeyButMask,
        pressed: bool,
    ) -> ButtonPressEvent {
        ButtonPressEvent {
            response_type: if pressed {
                BUTTON_PRESS_EVENT
            } else {
                BUTTON_RELEASE_EVENT
            },
            detail: button,
            root,
            event: self.window,
            root_x: self.root_x,
            root_y: self.root_y,
            event_x: self.local_x,
            event_y: self.local_y,
            state: if pressed {
                state
            } else {
                state | button_state_mask(button)
            },
            same_screen: true,
            ..Default::default()
        }
    }

    fn key(self, root: Window, response_type: u8, detail: u8, state: KeyButMask) -> KeyPressEvent {
        KeyPressEvent {
            response_type,
            detail,
            root,
            event: self.window,
            root_x: self.root_x,
            root_y: self.root_y,
            event_x: self.local_x,
            event_y: self.local_y,
            state,
            same_screen: true,
            ..Default::default()
        }
    }
}

fn point_in_rect(x: i32, y: i32, geom: &GetGeometryReply) -> bool {
    x >= geom.x as i32
        && y >= geom.y as i32
        && x < geom.x as i32 + geom.width as i32
        && y < geom.y as i32 + geom.height as i32
}

fn deepest_child_at_point(
    conn: &RustConnection,
    window: Window,
    local_x: i32,
    local_y: i32,
) -> Result<(Window, i32, i32)> {
    let tree = conn.query_tree(window)?.reply()?;
    for child in tree.children.iter().rev() {
        let Ok(geom) = conn.get_geometry(*child)?.reply() else {
            continue;
        };
        if !point_in_rect(local_x, local_y, &geom) {
            continue;
        }
        let child_x = local_x - geom.x as i32;
        let child_y = local_y - geom.y as i32;
        return deepest_child_at_point(conn, *child, child_x, child_y);
    }
    Ok((window, local_x, local_y))
}

fn window_path_at_point(
    conn: &RustConnection,
    window: Window,
    local_x: i32,
    local_y: i32,
) -> Result<Vec<(Window, i32, i32, EventMask)>> {
    let attributes = conn.get_window_attributes(window)?.reply()?;
    let mut path = vec![(window, local_x, local_y, attributes.all_event_masks)];
    let tree = conn.query_tree(window)?.reply()?;
    for child in tree.children.iter().rev() {
        let Ok(geom) = conn.get_geometry(*child)?.reply() else {
            continue;
        };
        if !point_in_rect(local_x, local_y, &geom) {
            continue;
        }
        let child_x = local_x - geom.x as i32;
        let child_y = local_y - geom.y as i32;
        path.extend(window_path_at_point(conn, *child, child_x, child_y)?);
        break;
    }
    Ok(path)
}

fn deepest_event_target(
    path: &[(Window, i32, i32, EventMask)],
    required_masks: EventMask,
) -> (Window, i32, i32) {
    path.iter()
        .rev()
        .find(|(_, _, _, selected)| selected.contains(required_masks))
        .or_else(|| path.last())
        .map(|&(window, x, y, _)| (window, x, y))
        .expect("window path always contains its toplevel")
}

fn click_event_target(path: &[(Window, i32, i32, EventMask)]) -> (Window, i32, i32) {
    deepest_event_target(path, EventMask::BUTTON_PRESS)
}

fn build_event_target(
    conn: &RustConnection,
    xid: u64,
    x: i32,
    y: i32,
    window: Window,
    local_x: i32,
    local_y: i32,
) -> Result<EventTarget> {
    let top = xid as Window;
    let root = conn.setup().roots[0].root;
    let root_pos = conn.translate_coordinates(top, root, 0, 0)?.reply()?;
    Ok(EventTarget {
        window,
        local_x: local_x as i16,
        local_y: local_y as i16,
        root_x: (root_pos.dst_x as i32 + x) as i16,
        root_y: (root_pos.dst_y as i32 + y) as i16,
    })
}

fn resolve_event_target(conn: &RustConnection, xid: u64, x: i32, y: i32) -> Result<EventTarget> {
    let top = xid as Window;
    let (window, local_x, local_y) = deepest_child_at_point(conn, top, x, y)?;
    build_event_target(conn, xid, x, y, window, local_x, local_y)
}

fn resolve_click_event_target(
    conn: &RustConnection,
    xid: u64,
    x: i32,
    y: i32,
) -> Result<EventTarget> {
    let top = xid as Window;
    let path = window_path_at_point(conn, top, x, y)?;
    // Button bindings commonly select only ButtonPress (Tk's <Button-1> is one
    // example). Route the complete synthetic click to that same client-owned
    // window: splitting release onto a different geometric leaf does not form a
    // coherent toolkit click sequence.
    let target = click_event_target(&path);
    build_event_target(conn, xid, x, y, target.0, target.1, target.2)
}

fn button_state_mask(button: u8) -> KeyButMask {
    match button {
        1 => KeyButMask::BUTTON1,
        2 => KeyButMask::BUTTON2,
        3 => KeyButMask::BUTTON3,
        4 => KeyButMask::BUTTON4,
        5 => KeyButMask::BUTTON5,
        _ => KeyButMask::from(0u16),
    }
}

/// Open an X11 connection for background input injection, failing *loudly* and
/// actionably when input cannot be delivered — rather than letting a pure
/// Wayland session fall through to an X11 path that silently no-ops yet reports
/// success (#1921). On a pure Wayland session with the native backend off, this
/// returns a clear error naming the fix; otherwise it connects and, on any
/// connect failure, surfaces DISPLAY so the cause is diagnosable.
fn connect_x11_for_input(req: Request<'_>) -> Result<(RustConnection, usize)> {
    if let Some(reason) = crate::wayland::wayland_input_unavailable_reason() {
        bail!("{reason}");
    }
    let (conn, screen) = RustConnection::connect(None).map_err(|e| {
        anyhow!(
            "cannot inject input: X11 connection failed (DISPLAY={:?}): {e}",
            std::env::var("DISPLAY").ok()
        )
    })?;
    req.fence(conn.stream())?;
    Ok((conn, screen))
}

/// A verified foreground window gets a routed press, a distinct release,
/// and a client queue barrier in Activated::report. Bare desktop XTest has
/// no such target or barrier. Preserve its delivered hold interval.
fn hold_unverified_tap(req: Request<'_>, hold: Duration) {
    use cua_driver_core::desktop_state::{Dispatch, Mode};
    if !matches!(Dispatch::current().focus_guard(),
        Some((Mode::Active | Mode::Borrowed, w)) if w.id != 0 && w.pid != 0)
    {
        req.pause(hold);
    }
}

/// How long dropping an abandoned call's [`Delivered`] waits for its
/// releases. It bounds the wait only: the releasing thread is not stopped,
/// and keeps the call's desktop lease until its X11 requests return.
const ABANDONED_RELEASE_WAIT: Duration = Duration::from_secs(2);

/// XTest presses this call queued, and whether each is still held. A route
/// releases what is held on its own connection, even after a failure.
/// Abandoning the call shuts that connection, so the releases it still owes
/// cannot go out there: dropping this then sends them on a fresh connection
/// from a thread that holds the call's [`action::Action`], and with it the
/// desktop, until those releases are done. The drop waits for them at most
/// [`ABANDONED_RELEASE_WAIT`]; past it the thread still holds the desktop.
/// The server ignores a release for a key or button that is already up.
struct Delivered<'a> {
    req: Request<'a>,
    conn: &'a RustConnection,
    presses: Vec<(u8, u8, bool)>,
    /// Where a drag began, and goes back to if it is cut short.
    home: Option<(i16, i16)>,
}

/// Release what is still held, latest first. A drag cut short instead lets go
/// of its modifiers, which could make the drop a copy, then goes back to its
/// start and releases the button there. One failure never skips the rest.
fn release_presses(
    conn: &RustConnection,
    presses: &[(u8, u8, bool)],
    home: Option<(i16, i16)>,
) -> Result<()> {
    use x11rb::protocol::xtest::ConnectionExt as _;
    let is_button = |press: &(u8, u8, bool)| press.0 == BUTTON_RELEASE_EVENT;
    let mut held: Vec<_> = presses.iter().rev().filter(|press| press.2).collect();
    let home = home.filter(|_| held.iter().any(|press| is_button(press)));
    if home.is_some() {
        held.sort_by_key(|press| is_button(press));
    }
    let mut result = Ok(());
    for press in held {
        if let Some((x, y)) = home.filter(|_| is_button(press)) {
            let moved = conn.xtest_fake_input(MOTION_NOTIFY_EVENT, 0, 0, x11rb::NONE, x, y, 0);
            result = result.and(moved.map(drop).map_err(Into::into));
            settle_synthetic_events(conn);
            sleep(CUT_SETTLE);
        }
        let sent = conn.xtest_fake_input(press.0, press.1, 0, x11rb::NONE, 0, 0, 0);
        result = result.and(sent.map(drop).map_err(Into::into));
    }
    result
}

impl<'a> Delivered<'a> {
    fn new(req: Request<'a>, conn: &'a RustConnection) -> Self {
        Self {
            req,
            conn,
            presses: Vec::new(),
            home: None,
        }
    }

    fn press<C>(
        &mut self,
        kind: u8,
        detail: u8,
        send: impl FnOnce() -> Result<C, x11rb::errors::ConnectionError>,
    ) -> Result<C> {
        let sent = self.req.send(send)?;
        self.presses.push((kind + 1, detail, true));
        Ok(sent)
    }

    /// The release of the latest held `detail` pressed by `kind + 1` went out.
    fn press_keys(&mut self, keys: impl IntoIterator<Item = u8>) -> Result<()> {
        use x11rb::protocol::xtest::ConnectionExt as _;
        let conn = self.conn;
        for code in keys {
            self.press(KEY_PRESS_EVENT, code, || {
                conn.xtest_fake_input(KEY_PRESS_EVENT, code, 0, x11rb::NONE, 0, 0, 0)
            })?;
        }
        Ok(())
    }

    fn released(&mut self, release: u8, detail: u8) {
        if let Some(press) = self
            .presses
            .iter_mut()
            .rev()
            .find(|press| **press == (release, detail, true))
        {
            press.2 = false;
        }
    }

    /// Release on `conn` whatever is still held, latest first.
    fn release_held(&mut self) -> Result<()> {
        let result = release_presses(self.conn, &self.presses, self.home);
        self.presses.iter_mut().for_each(|press| press.2 = false);
        result
    }

    /// The server took every release: nothing is owed after abandon.
    fn confirmed(&mut self) {
        self.presses.clear();
    }
}

impl Drop for Delivered<'_> {
    fn drop(&mut self) {
        if self.presses.is_empty() {
            return;
        }
        let Some(action) = self.req.abandoned() else {
            // A deadline or focus steal can veto the next press in a chord
            // without closing the connection. Release the admitted prefix.
            let _ = self.release_held();
            settle_synthetic_events(self.conn);
            return;
        };
        // The shut connection can have lost any release, so all go out again.
        let resend = |(kind, detail, _)| (kind, detail, true);
        let presses: Vec<_> = self.presses.drain(..).map(resend).collect();
        let home = self.home;
        let release = move |conn: &RustConnection| release_presses(conn, &presses, home);
        if let Err(error) = send_abandoned(action, release) {
            tracing::warn!("releasing the input of an abandoned call failed: {error:#}");
        }
    }
}

/// An XSendEvent event: its window, the clients selected, and its bytes.
type Posting = (Window, EventMask, [u8; 32]);

/// XSendEvent presses and the releases they still owe. Unlike XTest, a
/// repeated release reaches the target, so an abandoned call cannot send one
/// again to be sure. Its connection stays open from the first press until
/// this drops, and each release goes out once, there. Only a server that has
/// stopped reading gets them on a fresh connection instead.
struct Posted<'a> {
    req: Request<'a>,
    conn: &'a RustConnection,
    owed: Vec<Posting>,
    held: bool,
}

impl<'a> Posted<'a> {
    fn new(req: Request<'a>, conn: &'a RustConnection) -> Self {
        Self {
            req,
            conn,
            owed: Vec::new(),
            held: false,
        }
    }

    /// Admit `send`, which queues the presses that owe `releases` and
    /// flushes them.
    fn press<T>(
        &mut self,
        releases: impl IntoIterator<Item = Posting>,
        send: impl FnOnce() -> Result<T, x11rb::errors::ConnectionError>,
    ) -> Result<T> {
        let (held, owed) = (&mut self.held, &mut self.owed);
        self.req.send_hold(|| {
            // Before the send, which can fail with some presses delivered.
            *held = true;
            owed.extend(releases);
            send()
        })
    }

    /// Queue every owed release, latest first, for the caller to flush.
    fn release(&mut self) -> Result<Option<VoidCookie<'a, RustConnection>>> {
        let mut last = None;
        while let Some(&(window, mask, event)) = self.owed.last() {
            last = Some(self.conn.send_event(false, window, mask, event)?);
            self.owed.pop();
        }
        Ok(last)
    }

    /// The server took every release: nothing is left for the drop to settle.
    fn confirmed(mut self) {
        self.held = false;
        self.end_hold();
    }

    fn end_hold(&self) {
        if let Some(action) = self.req.action {
            action.end_hold();
        }
    }
}

impl Drop for Posted<'_> {
    fn drop(&mut self) {
        if !self.held {
            return;
        }
        let abandoned = self.req.abandoned();
        match abandoned.filter(|action| !action.is_holding()) {
            // The server stopped reading during a press, so abandoning shut
            // this connection with the releases unsent.
            Some(action) => {
                let owed = std::mem::take(&mut self.owed);
                let release = move |conn: &RustConnection| {
                    for (window, mask, event) in owed.into_iter().rev() {
                        conn.send_event(false, window, mask, event)?;
                    }
                    Ok(())
                };
                if let Err(error) = send_abandoned(action, release) {
                    tracing::warn!("releasing the input of an abandoned call failed: {error:#}");
                }
            }
            None => {
                if let Err(error) = self.release() {
                    tracing::warn!("releasing the input of a failed call failed: {error:#}");
                }
                // Shutting the connection discards what the server has not read.
                settle_synthetic_events(self.conn);
            }
        }
        self.end_hold();
    }
}

/// Run `send` on a fresh connection for an abandoned call whose own
/// connection is shut, holding `action` (and its desktop) until the server
/// has taken what it sent.
fn send_abandoned(
    action: Arc<action::Action>,
    send: impl FnOnce(&RustConnection) -> Result<()> + Send + 'static,
) -> Result<()> {
    let (done, finished) = std::sync::mpsc::channel();
    let pending = cua_driver_core::desktop_state::Dispatch::current().pending_release();
    std::thread::spawn(move || {
        let _pending = pending;
        let _desktop = action;
        let released = (|| -> Result<()> {
            let (conn, _) = RustConnection::connect(None)?;
            let sent = send(&conn);
            // Closing without this round trip can lose what was queued.
            conn.get_input_focus()?.reply()?;
            sent
        })();
        let _ = done.send(released);
    });
    finished.recv_timeout(ABANDONED_RELEASE_WAIT).map_err(|_| {
        anyhow!("the X server did not take the events within {ABANDONED_RELEASE_WAIT:?}")
    })?
}

/// Send a synthetic FocusIn event to a window without changing the actual X11 input focus.
/// This can trigger toolkit-level focus handlers (e.g., Qt5's AT-SPI bridge) without
/// moving the window manager's active window. Use with send_focus_out to restore state.
pub fn send_focus_in(req: Request<'_>, xid: u64) -> Result<()> {
    let (conn, _) = connect_x11_for_input(req)?;
    let window = xid as u32;

    let focus_in = FocusInEvent {
        response_type: FOCUS_IN_EVENT,
        detail: NotifyDetail::NONLINEAR,
        sequence: 0,
        event: window,
        mode: NotifyMode::NORMAL,
    };

    req.send(|| conn.send_event(false, window, EventMask::FOCUS_CHANGE, focus_in))?;
    conn.flush()?;
    Ok(())
}

/// Send a synthetic FocusOut event to restore focus state after send_focus_in.
pub fn send_focus_out(req: Request<'_>, xid: u64) -> Result<()> {
    let (conn, _) = connect_x11_for_input(req)?;
    let window = xid as u32;

    let focus_out = FocusOutEvent {
        response_type: FOCUS_OUT_EVENT,
        detail: NotifyDetail::NONLINEAR,
        sequence: 0,
        event: window,
        mode: NotifyMode::NORMAL,
    };

    req.send(|| conn.send_event(false, window, EventMask::FOCUS_CHANGE, focus_out))?;
    conn.flush()?;
    Ok(())
}

/// Round-trip to the X server before the short-lived connection that sent
/// synthetic events is dropped. A bare flush is not enough: the server may
/// discard the tail of a client's request stream when the connection closes,
/// which drops the last key or button event (observed under Xvfb).
fn settle_synthetic_events(conn: &RustConnection) {
    if let Ok(cookie) = conn.get_input_focus() {
        let _ = cookie.reply();
    }
}

/// Send a button click (down + up) to a window at window-local coordinates.
pub fn send_click(
    req: Request<'_>,
    xid: u64,
    x: i32,
    y: i32,
    count: usize,
    button: u8,
) -> Result<()> {
    send_click_with_modifiers(req, xid, x, y, count, button, &[])
}

/// Send a target-addressed X11 click whose event-state mask carries the named
/// modifiers. Unlike a plain AT-SPI action, this preserves multi-selection
/// semantics without changing the X input focus.
pub fn send_click_with_modifiers(
    req: Request<'_>,
    xid: u64,
    x: i32,
    y: i32,
    count: usize,
    button: u8,
    modifiers: &[&str],
) -> Result<()> {
    let (conn, _) = connect_x11_for_input(req)?;
    let root = conn.setup().roots[0].root;
    let modifier_state = modifiers_to_state(modifiers);
    let mut posted = Posted::new(req, &conn);

    for click in 0..count {
        if click > 0 {
            req.pause(multi_click_gap());
        }
        let target = resolve_click_event_target(&conn, xid, x, y)?;
        let press = target.button(root, button, modifier_state, true);
        let release = target.button(root, button, modifier_state, false);
        let window = target.window;

        // The event mask selects recipients independently of the payload type.
        // Select the press client for both payloads so a press-only toolkit
        // binding (such as Tk's <Button-1>) receives one coherent click.
        let (pressed, _reply) =
            posted.press([(window, EventMask::BUTTON_PRESS, release.into())], || {
                let pressed = conn.send_event(false, window, EventMask::BUTTON_PRESS, press)?;
                // The round trip `check` needs, sent in the same write.
                let reply = conn.get_input_focus()?;
                conn.flush()?;
                Ok((pressed, reply))
            })?;
        pressed.check()?;
        req.pause(click_gap());
        if let Some(released) = posted.release()? {
            released.check()?;
        }
    }
    posted.confirmed();
    Ok(())
}
pub(crate) fn button_target(
    target: cua_driver_core::os::WindowTarget,
    x: i32,
    y: i32,
    name: String,
) -> Result<cua_driver_core::os::Button> {
    let (conn, _) = connect_x11_for_input(Request::default())?;
    let hit = resolve_click_event_target(&conn, target.window.0, x, y)?;
    Ok(cua_driver_core::os::Button::new(
        target,
        hit.window.into(),
        name,
        (hit.root_x.into(), hit.root_y.into()),
        (hit.local_x.into(), hit.local_y.into()),
    ))
}

pub(crate) fn post_button(button: &cua_driver_core::os::Button, down: bool) -> Result<()> {
    let req = Request::default();
    let (conn, _) = connect_x11_for_input(req)?;
    let root = button.target.window.0 as u32;
    let window = button.receiver as u32;
    if targeted::window_pid(&conn, root) != Some(button.target.pid.0)
        || window != root && !targeted::is_ancestor(&conn, root, window)
    {
        bail!("The pointer target changed owners")
    }
    let receiver = EventTarget {
        window,
        root_x: button.screen.0 as i16,
        root_y: button.screen.1 as i16,
        local_x: button.local.0 as i16,
        local_y: button.local.1 as i16,
    };
    let name = crate::os::element::parse_mouse_button(&button.name);
    let event = receiver.button(
        conn.setup().roots[0].root,
        name,
        KeyButMask::default(),
        down,
    );
    if down {
        cua_driver_core::desktop_state::Dispatch::current().admit()?;
    }
    // As in send_click_with_modifiers, even the release payload must go
    // to the client that selected ButtonPress on this exact window.
    let request = conn.send_event(false, receiver.window, EventMask::BUTTON_PRESS, event)?;
    match request.check() {
        // The server might have delivered the event before the connection
        // closed. Only an X11 error confirms that the request failed.
        Err(x11rb::errors::ReplyError::ConnectionError(e)) => {
            Err(cua_driver_core::os::Refusal::uncertain(e.to_string()).into())
        }
        Err(e) => Err(e.into()),
        Ok(()) => Ok(()),
    }
}

pub fn send_button_down(req: Request<'_>, xid: u64, x: i32, y: i32, button: u8) -> Result<()> {
    let (conn, _) = connect_x11_for_input(req)?;
    let root = conn.setup().roots[0].root;
    let target = resolve_event_target(&conn, xid, x, y)?;
    let press = target.button(root, button, KeyButMask::default(), true);
    req.send(|| conn.send_event(false, target.window, EventMask::BUTTON_PRESS, press))?
        .check()?;
    settle_synthetic_events(&conn);
    Ok(())
}

pub fn send_motion(req: Request<'_>, xid: u64, x: i32, y: i32, button: Option<u8>) -> Result<()> {
    let (conn, _) = connect_x11_for_input(req)?;
    let root = conn.setup().roots[0].root;
    let target = resolve_event_target(&conn, xid, x, y)?;
    let motion = MotionNotifyEvent {
        response_type: MOTION_NOTIFY_EVENT,
        detail: Motion::NORMAL,
        sequence: 0,
        time: x11rb::CURRENT_TIME,
        root,
        event: target.window,
        child: x11rb::NONE,
        root_x: target.root_x,
        root_y: target.root_y,
        event_x: target.local_x,
        event_y: target.local_y,
        state: button
            .map(button_state_mask)
            .unwrap_or_else(|| KeyButMask::from(0u16)),
        same_screen: true,
    };
    req.send(|| conn.send_event(false, target.window, EventMask::POINTER_MOTION, motion))?;
    conn.flush()?;
    settle_synthetic_events(&conn);
    Ok(())
}

pub fn send_button_up(req: Request<'_>, xid: u64, x: i32, y: i32, button: u8) -> Result<()> {
    let (conn, _) = connect_x11_for_input(req)?;
    let root = conn.setup().roots[0].root;
    let target = resolve_event_target(&conn, xid, x, y)?;
    let release = target.button(root, button, KeyButMask::default(), false);
    conn.send_event(false, target.window, EventMask::BUTTON_RELEASE, release)?
        .check()?;
    settle_synthetic_events(&conn);
    Ok(())
}

/// Type a string by sending KeyPress/KeyRelease events for each character.
pub fn send_type_text(req: Request<'_>, xid: u64, text: &str) -> Result<()> {
    send_type_text_with_delay(req, xid, text, 0)
}

/// Pause for `d` unless it is zero.
fn pause_unless_zero(req: Request<'_>, d: Duration) {
    if !d.is_zero() {
        req.pause(d);
    }
}

#[cfg(test)]
fn type_text_with_preflight<G>(
    text: &str,
    keymap: &GetKeyboardMappingReply,
    mut remap: impl FnMut(char, &mut GetKeyboardMappingReply) -> Result<(u8, Option<G>)>,
    mut send: impl FnMut(u8, bool) -> Result<()>,
) -> Result<Vec<G>> {
    let mut mapping = keymap.clone();
    let mut guards = Vec::new();
    let mut resolved = std::collections::HashMap::new();
    let mut keys = Vec::new();
    for ch in text.chars() {
        let key = match resolved.get(&ch).copied() {
            Some(key) => key,
            None => {
                let key = match char_to_keycode_shift(&mapping, mpx_keyboard::keysym_for_char(ch)) {
                    Some(key) => key,
                    None => {
                        let (keycode, guard) = remap(ch, &mut mapping).map_err(|error| {
                            let needed = x11_text_plan::missing_keysym_count(
                                text,
                                keymap.keysyms_per_keycode,
                                &keymap.keysyms,
                            );
                            anyhow::anyhow!(
                                "typed 0 of {} characters: the text needs {needed} spare keycodes: {error:#}",
                                text.chars().count()
                            )
                        })?;
                        guards.extend(guard);
                        (keycode, false)
                    }
                };
                resolved.insert(ch, key);
                key
            }
        };
        keys.push(key);
    }
    for (keycode, needs_shift) in keys {
        send(keycode, needs_shift)?;
    }
    Ok(guards)
}

/// Type a string with an additional `inter_char_ms` delay between each character.
pub fn send_type_text_with_delay(
    req: Request<'_>,
    xid: u64,
    text: &str,
    inter_char_ms: u64,
) -> Result<()> {
    let (conn, _) = connect_x11_for_input(req)?;
    type_text_on(
        req,
        &conn,
        Some(xid as Window),
        text,
        TypePacing {
            delay_ms: inter_char_ms,
        },
    )
}

/// Type `text` into whatever window currently holds X keyboard focus, using the
/// XTest extension. Unlike [`send_type_text`] (synthetic XSendEvent, which GTK/Qt
/// silently drop for key input), XTest injects *real* input events, so they
/// actually reach the focused widget — a spreadsheet cell, a terminal, a canvas —
/// that exposes no AT-SPI EditableText interface to fill. There is no window
/// argument because XTest always delivers to the focused window; the caller
/// focuses the target by clicking it first. `\n`/`\t` map to Return/Tab.
pub fn send_type_text_xtest(req: Request<'_>, text: &str) -> Result<()> {
    send_type_text_xtest_paced(req, text, TypePacing::default())
}

/// [`send_type_text_xtest`] with the `delay_ms` contract in `pacing`.
pub fn send_type_text_xtest_paced(req: Request<'_>, text: &str, pacing: TypePacing) -> Result<()> {
    let (conn, _) = connect_x11_for_input(req)?;
    type_text_xtest(req, &conn, text, pacing)
}

pub(crate) fn type_text_xtest(
    req: Request<'_>,
    conn: &RustConnection,
    text: &str,
    pacing: TypePacing,
) -> Result<()> {
    type_text_on(req, conn, None, text, pacing)
}

fn type_text_on(
    req: Request<'_>,
    conn: &RustConnection,
    target: Option<Window>,
    text: &str,
    pacing: TypePacing,
) -> Result<()> {
    let mut sent = 0;
    let prev_gap = Cell::new(Duration::ZERO);
    let mapping = conn.get_keyboard_mapping(8, 248)?.reply()?;
    let per = mapping.keysyms_per_keycode;
    let batches = x11_text_plan::plan_text_batches(text, per, &mapping.keysyms)?;
    // XSendEvent encodes Shift in the event. Only real XTest keys
    // depend on the current keyboard lock and modifier assignments.
    enum Delivery<'a> {
        Window(Window),
        XTest {
            shift: u8,
            // Fields drop in declaration order: restore Caps Lock before
            // restoring latched and locked modifiers.
            _caps: Option<CapsLockOff<'a>>,
            _modifiers: Option<ModifiersOff<'a>>,
        },
    }
    let delivery = if let Some(window) = target {
        Delivery::Window(window)
    } else {
        let modmap = conn.get_modifier_mapping()?.reply()?;
        let kpm = modmap.keycodes_per_modifier() as usize;
        let shift = modmap
            .keycodes
            .iter()
            .take(kpm)
            .copied()
            .find(|&k| k != 0)
            .unwrap_or(50);
        // Clear latches first: the Caps Lock check reads the core state, which
        // counts a latched Lock as on.
        let modifiers = ModifiersOff::engage(req, conn, &modmap, &mapping)?;
        let caps =
            CapsLockOff::engage(req, conn, modmap.keycodes.get(kpm..2 * kpm).unwrap_or(&[]))?;
        Delivery::XTest {
            shift,
            _caps: caps,
            _modifiers: modifiers,
        }
    };
    let client = RefCell::new(TextClient::new(req, conn, target));
    let mut posted = Posted::new(req, conn);
    x11_text_plan::run_planned_batches(
        batches,
        text.chars().count(),
        |bindings| client.borrow_mut().bind_batch(per, bindings),
        |()| {
            client.borrow_mut().wait_after_bind();
            Ok(())
        },
        |key, has_extended| {
            if key.flush_before {
                conn.get_input_focus()?.reply()?;
                pause_unless_zero(req, x11_text_plan::boundary_pause(prev_gap.get()));
            }
            client.borrow_mut().record_recipient(key.keycode);
            let key_pacing = TypePacing {
                delay_ms: x11_text_plan::effective_delay_ms(pacing.delay_ms, has_extended),
            };
            match delivery {
                Delivery::XTest { shift, .. } => {
                    let mut delivered = Delivered::new(req, conn);
                    delivered.press_keys(
                        key.needs_shift
                            .then_some(shift)
                            .into_iter()
                            .chain([key.keycode]),
                    )?;
                    if !key_pacing.hold().is_zero() {
                        conn.flush()?;
                        pause_unless_zero(req, key_pacing.hold());
                    }
                    delivered.release_held()?;
                    conn.flush()?;
                    delivered.confirmed();
                }
                Delivery::Window(window) => {
                    let target = EventTarget {
                        window,
                        ..Default::default()
                    };
                    let root = conn.setup().roots[0].root;
                    let state = if key.needs_shift {
                        KeyButMask::SHIFT
                    } else {
                        KeyButMask::default()
                    };
                    let press = target.key(root, KEY_PRESS_EVENT, key.keycode, state);
                    let release = target.key(root, KEY_RELEASE_EVENT, key.keycode, state);
                    posted.press([(window, EventMask::KEY_RELEASE, release.into())], || {
                        conn.send_event(false, window, EventMask::KEY_PRESS, press)?;
                        conn.flush()
                    })?;
                    pause_unless_zero(req, key_pacing.hold());
                    posted.release()?;
                    conn.flush()?;
                }
            }
            client.borrow_mut().borrowed.mark_sent(key.keycode);
            let gap = key_pacing.gap();
            pause_unless_zero(req, gap);
            prev_gap.set(gap);
            sent += 1;
            if key_pacing.batch_boundary(sent) {
                // Bound what the server and client have queued before sending more.
                conn.get_input_focus()?.reply()?;
            }
            Ok(())
        },
        |()| {
            prev_gap.set(Duration::ZERO);
            client.borrow_mut().release()
        },
    )?;
    drop(delivery);
    // The server must process the final release before this connection closes.
    conn.get_input_focus()?.reply()?;
    posted.confirmed();
    Ok(())
}

/// Latched and locked modifiers that typing turns off for the text and puts
/// back afterwards. XTest key events go through the core keyboard's live XKB
/// state, so a modifier latched by StickyKeys or locked would turn each
/// character into a shortcut: with Ctrl latched, `c` arrives as Ctrl+C.
/// Caps Lock is left to [`CapsLockOff`]; Num Lock only changes the keypad,
/// which typing does not use, so it stays on. A modifier key that is held
/// down cannot be cleared this way, so the text is refused before any key.
struct ModifiersOff<'a> {
    req: Request<'a>,
    conn: &'a RustConnection,
    latched: u8,
    locked: u8,
}

impl<'a> ModifiersOff<'a> {
    fn engage(
        req: Request<'a>,
        conn: &'a RustConnection,
        modmap: &GetModifierMappingReply,
        mapping: &GetKeyboardMappingReply,
    ) -> Result<Option<Self>> {
        use x11rb::protocol::xkb::{self, ConnectionExt as _};
        if !use_xkb(conn)? {
            // Without XKB there are no latches, and only Lock locks.
            return Ok(None);
        }
        let state = conn.xkb_get_state(xkb::ID::USE_CORE_KBD.into())?.reply()?;
        if u16::from(state.base_mods) != 0 {
            bail!(
                "foreground_unavailable: a modifier key is held, so keys would not type what \
                 they say; {}",
                crate::wayland::NOTHING_TYPED
            );
        }
        let kept = u16::from(ModMask::LOCK) as u8 | num_lock_mask(modmap, mapping);
        let latched = u16::from(state.latched_mods) as u8;
        let locked = u16::from(state.locked_mods) as u8 & !kept;
        if latched | locked == 0 {
            return Ok(None);
        }
        let cleared = req.send(|| latch_lock_modifiers(conn, locked, 0, latched, 0))?;
        // Armed before the reply: a call abandoned while it waits has had
        // its modifiers cleared all the same, and dropping this restores them.
        let guard = Self {
            req,
            conn,
            latched,
            locked,
        };
        // A server that refuses the change stops the text before any key.
        cleared.check()?;
        Ok(Some(guard))
    }
}

/// Latch `latched` and lock `locked` on the core keyboard again.
fn restore_modifiers(conn: &RustConnection, latched: u8, locked: u8) -> Result<()> {
    if !use_xkb(conn)? {
        bail!("the X server no longer offers XKB");
    }
    latch_lock_modifiers(conn, locked, locked, latched, latched)?.check()?;
    Ok(())
}

impl Drop for ModifiersOff<'_> {
    fn drop(&mut self) {
        let (latched, locked) = (self.latched, self.locked);
        if restore_modifiers(self.conn, latched, locked).is_ok() {
            return;
        }
        let Some(action) = self.req.abandoned() else {
            return;
        };
        let restore = move |conn: &RustConnection| restore_modifiers(conn, latched, locked);
        if let Err(error) = send_abandoned(action, restore) {
            tracing::warn!(
                "restoring latched and locked modifiers after an abandoned call failed: {error:#}"
            );
        }
    }
}

/// Ask for XKB on `conn`; the server refuses other XKB requests until then.
fn use_xkb(conn: &RustConnection) -> Result<bool> {
    use x11rb::protocol::xkb::ConnectionExt as _;
    match conn.xkb_use_extension(1, 0) {
        Ok(cookie) => Ok(cookie.reply()?.supported),
        Err(x11rb::errors::ConnectionError::UnsupportedExtension) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// The modifier bits whose keys carry `Num_Lock`.
fn num_lock_mask(modmap: &GetModifierMappingReply, mapping: &GetKeyboardMappingReply) -> u8 {
    const NUM_LOCK: u32 = 0xff7f;
    let kpm = modmap.keycodes_per_modifier() as usize;
    let per = mapping.keysyms_per_keycode as usize;
    let mut mask = 0;
    for (index, row) in modmap.keycodes.chunks(kpm.max(1)).take(8).enumerate() {
        let num_lock = row.iter().any(|&keycode| {
            // An empty slot in a modifier row is keycode 0.
            let Some(slot) = (keycode as usize).checked_sub(8) else {
                return false;
            };
            mapping
                .keysyms
                .get(slot * per..(slot + 1) * per)
                .is_some_and(|syms| syms.contains(&NUM_LOCK))
        });
        if num_lock {
            mask |= 1 << index;
        }
    }
    mask
}

/// XkbLatchModifiers and XkbLockModifiers on the core keyboard in one
/// request. xcb-proto, and with it x11rb, has the latch values byte as
/// padding, so the request is sent with that byte filled in, as Xlib does.
fn latch_lock_modifiers(
    conn: &RustConnection,
    affect_locks: u8,
    locks: u8,
    affect_latches: u8,
    latches: u8,
) -> Result<VoidCookie<'_, RustConnection>> {
    use x11rb::connection::RequestConnection as _;
    use x11rb::protocol::xkb;
    let opcode = conn
        .extension_information(xkb::X11_EXTENSION_NAME)?
        .ok_or(x11rb::errors::ConnectionError::UnsupportedExtension)?
        .major_opcode;
    let request = xkb::LatchLockStateRequest {
        device_spec: xkb::ID::USE_CORE_KBD.into(),
        affect_mod_locks: affect_locks.into(),
        mod_locks: locks.into(),
        lock_group: false,
        group_lock: xkb::Group::M1,
        affect_mod_latches: affect_latches.into(),
        latch_group: false,
        group_latch: 0,
    };
    let (buffers, fds) = request.serialize(opcode);
    let mut bytes = buffers[0].to_vec();
    // modLatches: deviceSpec at 4..6, then affectModLocks, modLocks,
    // lockGroup, groupLock, affectModLatches, and modLatches at 11.
    bytes[11] = latches;
    Ok(conn.send_request_without_reply(&[std::io::IoSlice::new(&bytes)], fds)?)
}

struct CapsLockOff<'a> {
    req: Request<'a>,
    conn: &'a RustConnection,
    keycode: u8,
}

impl<'a> CapsLockOff<'a> {
    fn engage(
        req: Request<'a>,
        conn: &'a RustConnection,
        lock_keycodes: &[u8],
    ) -> Result<Option<Self>> {
        let root = conn.setup().roots[0].root;
        if !conn
            .query_pointer(root)?
            .reply()?
            .mask
            .contains(KeyButMask::LOCK)
        {
            return Ok(None);
        }
        let Some(keycode) = lock_keycodes.iter().copied().find(|&k| k != 0) else {
            return Ok(None);
        };
        req.send(|| Self::tap(conn, keycode))?;
        Ok(Some(Self { req, conn, keycode }))
    }

    fn tap(conn: &RustConnection, keycode: u8) -> Result<(), x11rb::errors::ConnectionError> {
        use x11rb::protocol::xtest::ConnectionExt as _;
        for kind in [KEY_PRESS_EVENT, KEY_RELEASE_EVENT] {
            conn.xtest_fake_input(kind, keycode, 0, x11rb::NONE, 0, 0, 0)?;
        }
        conn.flush()
    }
}

/// Turn Caps Lock back on with `keycode`, unless the user already did.
fn restore_caps_lock(conn: &RustConnection, keycode: u8) -> Result<()> {
    let root = conn.setup().roots[0].root;
    let mask = conn.query_pointer(root)?.reply()?.mask;
    if !mask.contains(KeyButMask::LOCK) {
        CapsLockOff::tap(conn, keycode)?;
    }
    Ok(())
}

impl Drop for CapsLockOff<'_> {
    fn drop(&mut self) {
        if restore_caps_lock(self.conn, self.keycode).is_ok() {
            return;
        }
        let Some(action) = self.req.abandoned() else {
            return;
        };
        let keycode = self.keycode;
        let restore = move |conn: &RustConnection| restore_caps_lock(conn, keycode);
        if let Err(error) = send_abandoned(action, restore) {
            tracing::warn!("turning Caps Lock back on after an abandoned call failed: {error:#}");
        }
    }
}

/// Press a named key (with optional modifiers) into whatever window holds X
/// keyboard focus, via the XTest extension. This is the REAL-input analogue of
/// [`send_key`]: XTest events are indistinguishable from physical input, so
/// GTK/Qt/Chromium/Firefox accept them — whereas the synthetic `XSendEvent`
/// path in [`send_key`] is silently dropped by those toolkits (they check the
/// `send_event` flag). Used by the `foreground` delivery rung, which activates
/// the target first, so XTest-to-focus lands on the intended widget.
///
/// Modifiers (e.g. `["ctrl"]`, `["ctrl","shift"]`) are pressed before and
/// released after the key. Modifier names resolve to their keysyms
/// (Control_L/Shift_L/Alt_L/Super_L), then to keycodes that are in the server's
/// modifier map, so the modifier mask actually engages. Sparse/headless keymaps
/// that lack a keysym borrow a spare keycode via
/// [`keycode_for_keysym`]; the returned guards restore the map on drop.
pub fn send_key_xtest(req: Request<'_>, key: &str, modifiers: &[&str]) -> Result<()> {
    let (conn, _) = connect_x11_for_input(req)?;
    let mut mapping = conn.get_keyboard_mapping(8, 248)?.reply()?;
    let mut guards = Vec::new();
    let mod_keycodes = modifier_codes(req, &conn, &mut mapping, modifiers, &mut guards)?;
    let keysym = key_name_to_keysym(key)?;
    let (keycode, needs_shift) = match char_to_keycode_shift(&mapping, keysym) {
        Some(found) => found,
        None => {
            let (kc, guard) = keycode_for_keysym(req, &conn, &mut mapping, keysym, key)?;
            if let Some(g) = guard {
                guards.push(g);
            }
            (kc, false)
        }
    };

    // Hold Shift around the key when it lives at the shifted level and the caller
    // didn't already pass Shift as a modifier. Resolve the Shift keycode from the
    // server's modifier map so the mask actually engages.
    let shift_requested = modifiers.iter().any(|m| m.eq_ignore_ascii_case("shift"));
    let auto_shift_kc = if needs_shift && !shift_requested {
        let modmap = conn.get_modifier_mapping()?.reply()?;
        let kpm = modmap.keycodes_per_modifier() as usize;
        modmap
            .keycodes
            .get(..kpm)
            .and_then(|s| s.iter().copied().find(|&k| k != 0))
    } else {
        None
    };

    // Press modifiers (+ auto-Shift), tap the key, release in reverse order.
    let mut delivered = Delivered::new(req, &conn);
    delivered.press_keys(
        mod_keycodes
            .into_iter()
            .chain(auto_shift_kc)
            .chain([keycode]),
    )?;
    // The server has routed the press before we queue its release.
    conn.get_input_focus()?.reply()?;
    hold_unverified_tap(req, DEFAULT_KEY_GAP);
    delivered.release_held()?;
    conn.flush()?;
    delivered.confirmed();

    // Round-trip so the server actually PROCESSES (delivers) the injected XTEST
    // key events before this function returns and drops its short-lived
    // connection. `flush()` only writes the requests to the socket; without a
    // following reply-bearing request the connection can close before the server
    // routes the KeyPress/KeyRelease to the focused window, and the events are
    // dropped. Observed under Xtigervnc: identical raw `xtest_fake_input` calls
    // deliver when the connection stays alive but vanish from this short-lived
    // one — pointer events (send_click_xtest_desktop) survive, keyboard events do
    // not. Unconditional (previously only ran for spare-keycode remaps).
    let _ = conn.get_input_focus()?.reply();
    if !guards.is_empty() {
        // Spare-keycode remap: give the target a beat to translate the events
        // under the temporary mapping before the guards restore it on drop.
        sleep(DEFAULT_KEY_GAP);
    }
    drop(guards);
    Ok(())
}

/// Screen-absolute click via the XTest extension — the desktop-target
/// foreground click. It warps the real pointer to `(x, y)` and injects a true
/// button press/release there, so the event lands on whatever window owns that
/// screen pixel (the Linux peer of the Windows `WindowFromPoint` + macOS
/// global-HID `CGEvent` desktop click).
///
/// XTest delivering to the focused / under-pointer window is precisely why the
/// *background* paths above use `XSendEvent` instead (see the module header) —
/// but it is exactly what desktop scope wants: the agent has located the target
/// by vision on the whole screen and issues a real screen-absolute pointer
/// click. `button` is an X button number (1=left, 2=middle, 3=right).
pub fn send_click_xtest_desktop(
    req: Request<'_>,
    x: i32,
    y: i32,
    button: u8,
    count: usize,
) -> Result<()> {
    send_click_xtest_desktop_with_modifiers(req, x, y, button, count, &[])
}

fn modifier_codes<'a>(
    req: Request<'a>,
    conn: &'a RustConnection,
    mapping: &mut GetKeyboardMappingReply,
    modifiers: &[&str],
    guards: &mut Vec<RemappedKeycode<'a>>,
) -> Result<Vec<u8>> {
    modifiers
        .iter()
        .map(|name| {
            let (code, guard) =
                keycode_for_keysym(req, conn, mapping, key_name_to_keysym(name)?, name)?;
            guards.extend(guard);
            Ok(code)
        })
        .collect()
}

/// Move into place with any requested modifiers held. Always release held
/// buttons and keys, even when a motion or a later press fails.
fn xtest_gesture(
    req: Request<'_>,
    modifiers: &[&str],
    (x, y): (i32, i32),
    gesture: impl FnOnce(&mut Delivered<'_>, Window) -> Result<()>,
) -> Result<()> {
    use x11rb::protocol::xtest::ConnectionExt as _;
    let (conn, screen) = connect_x11_for_input(req)?;
    let root = conn.setup().roots[screen].root;
    let mut guards = Vec::new();
    let mut delivered = Delivered::new(req, &conn);
    let result = (|| {
        if !modifiers.is_empty() {
            let mut mapping = conn.get_keyboard_mapping(8, 248)?.reply()?;
            delivered.press_keys(modifier_codes(
                req,
                &conn,
                &mut mapping,
                modifiers,
                &mut guards,
            )?)?;
        }
        req.send(|| conn.xtest_fake_input(MOTION_NOTIFY_EVENT, 0, 0, root, x as i16, y as i16, 0))?;
        gesture(&mut delivered, root)
    })();
    let released = delivered.release_held();
    let complete = (|| -> Result<()> {
        conn.get_input_focus()?.reply()?;
        Ok(())
    })();
    if complete.is_ok() {
        delivered.confirmed();
    }
    result.and(released).and(complete)
}

/// Real XTest click with physical modifier down/up transitions around the
/// pointer gesture. Used only after the caller selected foreground delivery.
pub fn send_click_xtest_desktop_with_modifiers(
    req: Request<'_>,
    x: i32,
    y: i32,
    button: u8,
    count: usize,
    modifiers: &[&str],
) -> Result<()> {
    use x11rb::protocol::xtest::ConnectionExt as _;
    xtest_gesture(req, modifiers, (x, y), |delivered, root| {
        let conn = delivered.conn;
        let count = count.max(1);
        for click_index in 0..count {
            let press = delivered.press(BUTTON_PRESS_EVENT, button, || {
                conn.xtest_fake_input(BUTTON_PRESS_EVENT, button, 0, root, x as i16, y as i16, 0)
            })?;
            // Confirm the press before queueing the corresponding release.
            press.check()?;
            hold_unverified_tap(req, click_gap());
            conn.xtest_fake_input(BUTTON_RELEASE_EVENT, button, 0, root, x as i16, y as i16, 0)?
                .check()?;
            delivered.released(BUTTON_RELEASE_EVENT, button);
            if click_index + 1 < count {
                // Keep the existing gap between completed click pairs.
                req.pause(multi_click_gap());
            }
        }
        Ok(())
    })
}

/// Move the real X11 pointer to a screen-absolute desktop coordinate.
pub fn send_move_xtest_desktop(req: Request<'_>, x: i32, y: i32) -> Result<()> {
    use x11rb::protocol::xtest::ConnectionExt as _;
    let (conn, screen_num) = connect_x11_for_input(req)?;
    let root = conn.setup().roots[screen_num].root;
    req.send(|| conn.xtest_fake_input(MOTION_NOTIFY_EVENT, 0, 0, root, x as i16, y as i16, 0))?;
    conn.flush()?;
    let _ = conn.get_input_focus()?.reply();
    Ok(())
}

/// Scroll the window under a screen-absolute point via real XTest wheel-button
/// events. X11 buttons 4/5 are vertical up/down and 6/7 horizontal left/right.
pub fn send_scroll_xtest_desktop(
    req: Request<'_>,
    x: i32,
    y: i32,
    direction: &str,
    amount: usize,
) -> Result<()> {
    use x11rb::protocol::xtest::ConnectionExt as _;
    let button = match direction {
        "up" => 4,
        "down" => 5,
        "left" => 6,
        "right" => 7,
        other => anyhow::bail!("unknown desktop scroll direction: {other}"),
    };
    let (conn, screen_num) = connect_x11_for_input(req)?;
    let root = conn.setup().roots[screen_num].root;
    req.send(|| conn.xtest_fake_input(MOTION_NOTIFY_EVENT, 0, 0, root, x as i16, y as i16, 0))?;
    let mut delivered = Delivered::new(req, &conn);
    for _ in 0..amount.max(1) {
        delivered.press(BUTTON_PRESS_EVENT, button, || {
            conn.xtest_fake_input(BUTTON_PRESS_EVENT, button, 0, root, x as i16, y as i16, 0)
        })?;
        conn.xtest_fake_input(BUTTON_RELEASE_EVENT, button, 0, root, x as i16, y as i16, 0)?;
        delivered.released(BUTTON_RELEASE_EVENT, button);
    }
    conn.flush()?;
    delivered.confirmed();
    let _ = conn.get_input_focus()?.reply();
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn send_drag_xtest_desktop_with_modifiers(
    req: Request<'_>,
    from_x: i32,
    from_y: i32,
    to_x: i32,
    to_y: i32,
    button: u8,
    duration_ms: u64,
    steps: usize,
    modifiers: &[&str],
) -> Result<()> {
    let end = (f64::from(to_x), f64::from(to_y));
    let path = DragPath::new((f64::from(from_x), f64::from(from_y)), end, steps);
    send_drag_path_xtest_desktop_with_modifiers(req, &path, button, duration_ms, modifiers)
}

pub fn send_drag_path_xtest_desktop_with_modifiers(
    req: Request<'_>,
    path: &DragPath,
    button: u8,
    duration_ms: u64,
    modifiers: &[&str],
) -> Result<()> {
    use x11rb::protocol::xtest::ConnectionExt as _;
    let (from_x, from_y) = (path.start().0.round() as i32, path.start().1.round() as i32);
    let (to_x, to_y) = (path.end().0.round() as i32, path.end().1.round() as i32);
    let delay = path.pause(Duration::from_millis(duration_ms));
    xtest_gesture(req, modifiers, (from_x, from_y), |delivered, root| {
        let conn = delivered.conn;
        let _held = req.drag(Duration::from_millis(duration_ms));
        delivered.home = Some((from_x as i16, from_y as i16));
        delivered.press(BUTTON_PRESS_EVENT, button, || {
            conn.xtest_fake_input(
                BUTTON_PRESS_EVENT,
                button,
                0,
                root,
                from_x as i16,
                from_y as i16,
                0,
            )
        })?;
        conn.flush()?;
        for (x, y) in path.points() {
            req.send(|| {
                conn.xtest_fake_input(
                    MOTION_NOTIFY_EVENT,
                    0,
                    0,
                    root,
                    x.round() as i16,
                    y.round() as i16,
                    0,
                )
            })?;
            conn.flush()?;
            if !delay.is_zero() {
                req.pause(delay);
            }
        }
        conn.xtest_fake_input(
            BUTTON_RELEASE_EVENT,
            button,
            0,
            root,
            to_x as i16,
            to_y as i16,
            0,
        )?;
        delivered.released(BUTTON_RELEASE_EVENT, button);
        Ok(())
    })
}

/// Send a named key press to a window.
pub fn send_key(req: Request<'_>, xid: u64, key: &str, modifiers: &[&str]) -> Result<()> {
    send_key_to_target(req, xid, None, key, modifiers)
}

/// Send a named key to the deepest child at window-local coordinates without
/// activating the window. Coordinate keyboard actions use this so embedded
/// Chromium renderers receive the event on their input surface rather than on
/// the native top-level wrapper.
pub fn send_key_at(
    req: Request<'_>,
    xid: u64,
    x: i32,
    y: i32,
    key: &str,
    modifiers: &[&str],
) -> Result<()> {
    send_key_to_target(req, xid, Some((x, y)), key, modifiers)
}

fn send_key_to_target(
    req: Request<'_>,
    xid: u64,
    point: Option<(i32, i32)>,
    key: &str,
    modifiers: &[&str],
) -> Result<()> {
    let (conn, _) = connect_x11_for_input(req)?;
    let target = point
        .map(|(x, y)| resolve_event_target(&conn, xid, x, y))
        .transpose()?;
    let target = target.unwrap_or(EventTarget {
        window: xid as Window,
        ..Default::default()
    });
    let window = target.window;
    let root = conn.setup().roots[0].root;

    // Resolve the named key to a keysym, then to a keycode. On sparse/headless
    // keymaps (e.g. a minimal Xwayland :0) the keysym may have no keycode at all
    // — historically this failed with "Keysym 0x.. not in keyboard map".
    // `keycode_for_keysym` instead borrows a spare keycode and hands back a guard
    // that restores the original mapping once the event has been delivered.
    let keysym = key_name_to_keysym(key)?;
    let mut mapping = conn.get_keyboard_mapping(8, 248)?.reply()?;
    let (keycode, remap_guard) = keycode_for_keysym(req, &conn, &mut mapping, keysym, key)?;

    // XSendEvent's state mask describes modifiers for one key event, but does
    // not update Chromium's internal modifier state by itself. Emit the
    // modifier transitions as part of the background chord so web handlers see
    // the same ordered sequence as physical input without activating the
    // target window.
    let mut remap_guards = Vec::new();
    let modifier_keycodes = modifier_codes(req, &conn, &mut mapping, modifiers, &mut remap_guards)?;
    let release = |keycode, state: u16| -> Posting {
        let event = target.key(root, KEY_RELEASE_EVENT, keycode, state.into());
        (window, EventMask::KEY_RELEASE, event.into())
    };
    let chord = modifier_keycodes
        .iter()
        .zip(modifiers)
        .map(|(&code, modifier)| (code, u16::from(modifiers_to_state(&[*modifier]))));
    let mut state = 0u16;
    let mut presses = Vec::with_capacity(modifiers.len() + 1);
    for (code, bit) in chord.clone() {
        presses.push(target.key(root, KEY_PRESS_EVENT, code, state.into()));
        state |= bit;
    }
    presses.push(target.key(root, KEY_PRESS_EVENT, keycode, state.into()));
    let mut releases = vec![release(keycode, state)];
    for (code, bit) in chord.rev() {
        releases.push(release(code, state));
        state &= !bit;
    }
    // Owed releases go out latest first.
    releases.reverse();
    let mut posted = Posted::new(req, &conn);
    posted.press(releases, || {
        for press in presses {
            conn.send_event(false, window, EventMask::KEY_PRESS, press)?;
        }
        conn.flush()
    })?;
    req.pause(DEFAULT_KEY_GAP);
    posted.release()?;
    // Deliver releases before closing the connection, even without a key remap.
    conn.get_input_focus()?.reply()?;

    // If we borrowed a spare keycode for this keysym, give the target client a
    // moment to translate the synthetic event under the temporary mapping before
    // we restore it. The keycode->keysym lookup is client-side, so restoring too
    // eagerly would race delivery. A server round-trip (which only returns once
    // our queued requests have been processed) plus a short settle keeps that
    // race closed; the guard then reinstates the original keysyms on drop.
    if remap_guard.is_some() || !remap_guards.is_empty() {
        sleep(DEFAULT_KEY_GAP);
        drop(remap_guard);
        settle_synthetic_events(&conn);
    }
    posted.confirmed();
    Ok(())
}

/// Find the keycode that emits `keysym`, plus whether Shift must be held (the
/// keysym sits in the shifted column of the keyboard map). Prefers the
/// unshifted column when a keysym appears in both. Keysym for ASCII / Latin-1
/// is just the codepoint.
fn char_to_keycode_shift(mapping: &GetKeyboardMappingReply, keysym: u32) -> Option<(u8, bool)> {
    x11_text_plan::lookup_keycode_shift(mapping.keysyms_per_keycode, &mapping.keysyms, keysym)
}

/// Map a human key name (e.g. "Return", "F5", "a") to its X11 keysym. Pure name
/// resolution — no server interaction — split out from keycode lookup so the
/// keysym can be remapped onto a spare keycode when the keymap lacks it.
/// Resolve a key name in the shared X keysym vocabulary, or error on an
/// unknown name. Exposed crate-wide so input-adjacent paths (e.g. the
/// press_key terminal short-circuit gate) can test key identity against
/// this canonical mapping instead of a local string comparison.
pub(crate) fn key_name_to_keysym(key: &str) -> Result<u32> {
    // Common X11 keysym names.
    let keysym: u32 = match key.to_lowercase().as_str() {
        "return" | "enter" => 0xFF0D,
        "tab" => 0xFF09,
        "escape" | "esc" => 0xFF1B,
        "space" | " " => 0x0020,
        "backspace" => 0xFF08,
        "delete" | "del" => 0xFFFF,
        "insert" | "ins" => 0xFF63,
        "home" => 0xFF50,
        "end" => 0xFF57,
        "pageup" | "pgup" | "page_up" => 0xFF55,
        "pagedown" | "pgdn" | "page_down" => 0xFF56,
        "up" => 0xFF52,
        "down" => 0xFF54,
        "left" => 0xFF51,
        "right" => 0xFF53,
        "f1" => 0xFFBE,
        "f2" => 0xFFBF,
        "f3" => 0xFFC0,
        "f4" => 0xFFC1,
        "f5" => 0xFFC2,
        "f6" => 0xFFC3,
        "f7" => 0xFFC4,
        "f8" => 0xFFC5,
        "f9" => 0xFFC6,
        "f10" => 0xFFC7,
        "f11" => 0xFFC8,
        "f12" => 0xFFC9,
        "shift" => 0xFFE1,
        "ctrl" | "control" => 0xFFE3,
        "alt" => 0xFFE9,
        "super" | "meta" | "win" | "cmd" => 0xFFEB,
        "capslock" => 0xFFE5,
        "numlock" => 0xFF7F,
        // Common X keysym names for punctuation. The single-char branch below
        // already resolves the literal glyph ("+", "=", "*", "/"), but callers
        // that speak the X keysym-name vocabulary may pass the spelled-out name.
        // For the ASCII range the keysym value equals the codepoint.
        "plus" => 0x2B,
        "minus" | "dash" => 0x2D,
        "equal" | "equals" => 0x3D,
        "asterisk" | "star" => 0x2A,
        "slash" => 0x2F,
        "backslash" => 0x5C,
        "period" | "dot" => 0x2E,
        "comma" => 0x2C,
        "semicolon" => 0x3B,
        "colon" => 0x3A,
        "underscore" => 0x5F,
        "parenleft" => 0x28,
        "parenright" => 0x29,
        s if s.len() == 1 => s.chars().next().unwrap() as u32,
        _ => anyhow::bail!("Unknown key: {key}"),
    };
    Ok(keysym)
}

#[cfg(test)]
mod admission_tests {
    use super::*;

    #[test]
    fn an_x11_send_past_its_action_is_refused_before_it_is_queued() {
        let action = action::Action::new(Duration::from_secs(60));
        let req = Request::new(&action);
        assert_eq!(req.send(|| Ok::<_, anyhow::Error>(1)).unwrap(), 1);
        action.abandon();
        req.send(|| -> Result<()> { panic!("queued after abandon") })
            .unwrap_err();

        let expired = action::Action::new(Duration::ZERO);
        let req = Request::new(&expired);
        req.send(|| -> Result<()> { panic!("queued past the deadline") })
            .unwrap_err();
    }

    use std::io::{BufRead, BufReader};

    struct Server(std::process::Child);
    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn private_display() -> (Server, String) {
        let mut server = Server(
            std::process::Command::new("Xvfb")
                .args(["-displayfd", "1", "-nolisten", "tcp"])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("install xvfb to run X11 input tests"),
        );
        let mut number = String::new();
        BufReader::new(server.0.stdout.take().unwrap())
            .read_line(&mut number)
            .unwrap();
        let display = format!(":{}", number.trim());
        (server, display)
    }

    /// Map a window whose client reads its events only after `busy`, then
    /// answers every ping. Returns the window and the time of its first read.
    fn busy_client(
        display: &str,
        answers_to: Option<EventMask>,
        busy: Duration,
    ) -> (Window, std::thread::JoinHandle<Instant>) {
        use x11rb::wrapper::ConnectionExt as _;
        let (client, screen) = RustConnection::connect(Some(display)).unwrap();
        let root = client.setup().roots[screen].root;
        let window = client.generate_id().unwrap();
        client
            .create_window(
                0,
                window,
                root,
                0,
                0,
                50,
                50,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap();
        if answers_to.is_some() {
            let atom = |name: &[u8]| client.intern_atom(false, name).unwrap().reply();
            let protocols = atom(b"WM_PROTOCOLS").unwrap().atom;
            let ping = atom(b"_NET_WM_PING").unwrap().atom;
            client
                .change_property32(
                    PropMode::REPLACE,
                    window,
                    protocols,
                    AtomEnum::ATOM,
                    &[ping],
                )
                .unwrap();
        }
        client.map_window(window).unwrap();
        client.get_input_focus().unwrap().reply().unwrap();
        let answering = std::thread::spawn(move || {
            sleep(busy);
            let read_at = Instant::now();
            let until = read_at + Duration::from_millis(400);
            while let Some(event) = event_before(&client, until) {
                if let (x11rb::protocol::Event::ClientMessage(mut pong), Some(mask)) =
                    (event, answers_to)
                {
                    pong.response_type = CLIENT_MESSAGE_EVENT;
                    pong.window = root;
                    client.send_event(false, root, mask, pong).unwrap();
                    client.flush().unwrap();
                }
            }
            read_at
        });
        (window, answering)
    }

    #[test]
    fn a_pointer_step_is_reported_once_and_only_after_the_watch_began() {
        use x11rb::protocol::{xinput::ConnectionExt as _, xtest::ConnectionExt as _};
        let (_server, display) = private_display();
        let (user, _) = RustConnection::connect(Some(&display)).unwrap();
        user.xinput_xi_query_version(2, 2).unwrap().reply().unwrap();
        // The id every X server gives its first master pointer.
        let pointer = 2;
        let step = || {
            let relative = 1;
            user.xtest_fake_input(MOTION_NOTIFY_EVENT, relative, 0, x11rb::NONE, 1, 0, 0)
                .unwrap()
                .check()
                .unwrap();
        };
        let reported = |motion: &PointerMotion| {
            let conn = motion.0.as_ref().expect("motion can be watched");
            let mut reports = 0;
            conn.get_input_focus().unwrap().reply().unwrap();
            while let Some(event) = conn.poll_for_event().unwrap() {
                reports += i32::from(matches!(event, x11rb::protocol::Event::XinputRawMotion(_)));
            }
            reports
        };
        step();
        let motion = PointerMotion::watch(Some(&display), pointer);
        assert_eq!(reported(&motion), 0);
        step();
        motion.pause(Duration::from_secs(3600));
        // The pause took the one report there was.
        assert_eq!(reported(&motion), 0);
        step();
        assert_eq!(reported(&motion), 1);

        // Nothing to report: the pause is bounded, watched or not.
        for motion in [motion, PointerMotion::watch(Some(":none"), pointer)] {
            let started = Instant::now();
            motion.pause(PointerMotion::UNFED);
            assert!(started.elapsed() >= PointerMotion::UNFED);
        }
    }

    #[test]
    fn input_counts_as_handled_only_after_a_busy_client_answered() {
        let (_server, display) = private_display();
        let (conn, _) = RustConnection::connect(Some(&display)).unwrap();
        let (window, answering) = busy_client(
            &display,
            Some(EventMask::SUBSTRUCTURE_NOTIFY),
            Duration::from_millis(80),
        );
        let until = Instant::now() + Duration::from_secs(5);
        assert!(client_handled_input(&conn, window, until));
        let handled_at = Instant::now();
        assert!(handled_at < until);
        assert!(
            handled_at >= answering.join().unwrap() + crate::x11_focus_ready::POST_FOCUS_SETTLE
        );
    }

    #[test]
    fn a_pointer_settle_waits_for_a_busy_client_and_never_past_its_cap() {
        let (_server, display) = private_display();
        let (conn, _) = RustConnection::connect(Some(&display)).unwrap();
        let answers_to = Some(EventMask::SUBSTRUCTURE_NOTIFY);
        let (window, answering) = busy_client(&display, answers_to, Duration::from_millis(80));
        let until = Instant::now() + Duration::from_secs(5);
        assert!(client_dispatched(&conn, window, until));
        let handled_at = Instant::now();
        assert!(handled_at < until);
        assert!(handled_at >= answering.join().unwrap());

        let (stuck, _) = busy_client(&display, answers_to, Duration::from_secs(1));
        let until = Instant::now() + Duration::from_millis(50);
        assert!(!client_dispatched(&conn, stuck, until));
        assert!(Instant::now() >= until);
    }

    #[test]
    fn a_ping_answer_sent_the_way_qt_sends_it_is_heard() {
        let (_server, display) = private_display();
        let (conn, _) = RustConnection::connect(Some(&display)).unwrap();
        let (qt, _) = busy_client(
            &display,
            Some(EventMask::STRUCTURE_NOTIFY | EventMask::SUBSTRUCTURE_REDIRECT),
            Duration::ZERO,
        );
        assert!(ping_client(&conn, Some(qt), Duration::from_millis(300)) == ClientSync::Confirmed);
    }

    #[test]
    fn input_is_never_called_handled_without_an_answer_in_time() {
        let (_server, display) = private_display();
        let (conn, _) = RustConnection::connect(Some(&display)).unwrap();
        let (silent, _) = busy_client(&display, None, Duration::ZERO);
        let until = Instant::now() + Duration::from_secs(5);
        assert!(!client_handled_input(&conn, silent, until));
        let (stuck, _) = busy_client(
            &display,
            Some(EventMask::SUBSTRUCTURE_NOTIFY),
            Duration::from_secs(1),
        );
        let until = Instant::now() + Duration::from_millis(60);
        assert!(!client_handled_input(&conn, stuck, until));
        assert!(Instant::now() >= until);
    }

    #[test]
    fn a_popup_wait_ends_at_the_next_paint_not_at_pixels_already_there() {
        let (_server, display) = private_display();
        let (conn, _) = RustConnection::connect(Some(&display)).unwrap();
        let (client, screen) = RustConnection::connect(Some(&display)).unwrap();
        let screen = &client.setup().roots[screen];
        let popup = client.generate_id().unwrap();
        let look = CreateWindowAux::new()
            .override_redirect(1)
            .background_pixel(screen.white_pixel);
        client
            .create_window(
                0,
                popup,
                screen.root,
                0,
                0,
                50,
                50,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &look,
            )
            .unwrap();
        client.map_window(popup).unwrap();
        client.get_input_focus().unwrap().reply().unwrap();

        let until = Instant::now() + Duration::from_millis(100);
        hover::await_paint(&conn, popup, until);
        assert!(
            Instant::now() >= until,
            "nothing painted after the wait began"
        );

        let painting = std::thread::spawn(move || {
            sleep(Duration::from_millis(100));
            let painted_at = Instant::now();
            client.clear_area(false, popup, 0, 0, 0, 0).unwrap();
            client.flush().unwrap();
            sleep(Duration::from_millis(200));
            painted_at
        });
        let until = Instant::now() + Duration::from_secs(5);
        hover::await_paint(&conn, popup, until);
        let ended_at = Instant::now();
        assert!(ended_at < until);
        assert!(ended_at >= painting.join().unwrap());
    }

    #[test]
    fn a_veto_between_presses_releases_the_admitted_modifier() -> Result<()> {
        use cua_driver_core::desktop_state::{Dispatch, Mode, Window as Target, Worker};
        use x11rb::protocol::xtest::ConnectionExt as _;
        let (_server, display) = private_display();
        let (conn, screen) = RustConnection::connect(Some(&display))?;
        let root = conn.setup().roots[screen].root;
        conn.set_input_focus(InputFocus::PARENT, root, x11rb::CURRENT_TIME)?;
        let target = Target {
            pid: std::process::id(),
            id: root.into(),
        };
        let worker = Worker::begin(target, target, Mode::Active, |_| Ok(()))?;
        worker.validate(|| {
            anyhow::ensure!(conn.get_input_focus()?.reply()?.focus == root);
            Ok(())
        })?;
        let key = conn.get_modifier_mapping()?.reply()?.keycodes[0];
        let held = || -> Result<bool> {
            Ok(conn.query_keymap()?.reply()?.keys[usize::from(key / 8)] & (1 << (key % 8)) != 0)
        };
        assert!(!held()?);
        worker.run(|| {
            let mut keys = Delivered::new(Request::default(), &conn);
            keys.press(KEY_PRESS_EVENT, key, || {
                conn.xtest_fake_input(KEY_PRESS_EVENT, key, 0, x11rb::NONE, 0, 0, 0)
            })?;
            assert!(held()?);
            Dispatch::current().interrupt("test cancellation");
            keys.press::<()>(KEY_PRESS_EVENT, key, || panic!("queued after cancellation"))
                .unwrap_err();
            Ok(())
        })?;
        assert!(!held()?, "Shift was still down after the interrupted chord");
        Ok(())
    }

    #[test]
    fn a_drag_abandoned_after_its_press_still_releases_the_button() {
        let (_server, display) = private_display();
        let _display = crate::test_env::x11_display(&display);
        let action = action::Action::new(Duration::from_secs(60));
        let dragging = {
            let action = action.clone();
            std::thread::spawn(move || {
                let req = Request::new(&action);
                send_drag_xtest_desktop_with_modifiers(req, 10, 10, 200, 200, 1, 3000, 30, &[])
            })
        };
        let (observer, screen) = RustConnection::connect(Some(&display)).unwrap();
        let root = observer.setup().roots[screen].root;
        let held = || {
            let mask = observer.query_pointer(root).unwrap().reply().unwrap().mask;
            mask.contains(KeyButMask::BUTTON1)
        };
        let pressed_by = std::time::Instant::now() + Duration::from_secs(2);
        while !held() {
            assert!(
                std::time::Instant::now() < pressed_by,
                "the drag never pressed"
            );
            sleep(Duration::from_millis(20));
        }
        action.abandon();
        dragging.join().unwrap().unwrap_err();
        assert!(!held(), "the abandoned drag left button 1 held");
        let at = observer.query_pointer(root).unwrap().reply().unwrap();
        assert_eq!((at.root_x, at.root_y), (10, 10), "dropped on the way");
    }

    /// Keys and buttons, as `(is_press, detail)`.
    type Edges = Vec<(bool, u32)>;

    /// What `observer` saw, and where the pointer was at each button release.
    fn seen_input(observer: &RustConnection) -> (Edges, Vec<(i32, i32)>) {
        use x11rb::protocol::Event;
        let mut seen = Vec::new();
        let mut drops = Vec::new();
        observer.get_input_focus().unwrap().reply().unwrap();
        while let Some(event) = observer.poll_for_event().unwrap() {
            match event {
                Event::XinputRawKeyPress(e) => seen.push((true, e.detail)),
                Event::XinputRawKeyRelease(e) => seen.push((false, e.detail)),
                Event::XinputButtonPress(e) => seen.push((true, e.detail)),
                Event::XinputButtonRelease(e) => {
                    seen.push((false, e.detail));
                    drops.push((e.root_x >> 16, e.root_y >> 16));
                }
                _ => {}
            }
        }
        (seen, drops)
    }

    #[test]
    fn only_a_drag_cut_short_returns_to_its_start_before_the_button_comes_up() {
        use x11rb::protocol::xinput::{ConnectionExt as _, EventMask as XiMask, XIEventMask};
        use x11rb::protocol::xtest::ConnectionExt as _;
        let (_server, display) = private_display();
        let _display = crate::test_env::x11_display(&display);
        let (observer, screen) = RustConnection::connect(Some(&display)).unwrap();
        let root = observer.setup().roots[screen].root;
        let version = observer.xinput_xi_query_version(2, 2).unwrap();
        version.reply().unwrap();
        let mask = XIEventMask::RAW_KEY_PRESS
            | XIEventMask::RAW_KEY_RELEASE
            | XIEventMask::BUTTON_PRESS
            | XIEventMask::BUTTON_RELEASE;
        // 1 is XIAllMasterDevices.
        let masters = XiMask {
            deviceid: 1,
            mask: vec![mask],
        };
        let selected = observer.xinput_xi_select_events(root, &[masters]).unwrap();
        selected.check().unwrap();

        let req = Request::default();
        send_drag_xtest_desktop_with_modifiers(req, 10, 10, 200, 200, 1, 50, 5, &[]).unwrap();
        assert_eq!(
            seen_input(&observer),
            (vec![(true, 1), (false, 1)], vec![(200, 200)])
        );

        let key = observer.get_modifier_mapping().unwrap().reply().unwrap();
        let key = key.keycodes[0];
        let cut = xtest_gesture(req, &[], (10, 10), |delivered, _| {
            delivered.home = Some((10, 10));
            let conn = delivered.conn;
            for (kind, detail) in [(KEY_PRESS_EVENT, key), (BUTTON_PRESS_EVENT, 1)] {
                delivered.press(kind, detail, || {
                    conn.xtest_fake_input(kind, detail, 0, x11rb::NONE, 0, 0, 0)
                })?;
            }
            conn.xtest_fake_input(MOTION_NOTIFY_EVENT, 0, 0, x11rb::NONE, 90, 90, 0)?;
            bail!("cut")
        });
        assert_eq!(cut.unwrap_err().to_string(), "cut");
        // The modifier is up before the drop, which could make it a copy.
        let (seen, drops) = seen_input(&observer);
        let key = u32::from(key);
        assert_eq!(seen, [(true, key), (true, 1), (false, key), (false, 1)]);
        assert_eq!(drops, [(10, 10)]);
    }

    #[test]
    fn a_drag_picture_is_passive_and_a_menu_is_not() {
        use x11rb::protocol::xtest::ConnectionExt as _;
        use x11rb::wrapper::ConnectionExt as _;
        let (_server, display) = private_display();
        let connect = || RustConnection::connect(Some(&display)).unwrap();
        let x = focus_guard::X::on(connect()).unwrap();
        let (source, screen) = connect();
        let (other, _) = connect();
        let root = source.setup().roots[screen].root;
        let popup = |client: &RustConnection| {
            let window = client.generate_id().unwrap();
            let look = CreateWindowAux::new().override_redirect(1);
            let class = WindowClass::INPUT_OUTPUT;
            client
                .create_window(0, window, root, 20, 20, 50, 50, 0, class, 0, &look)
                .unwrap()
                .check()
                .unwrap();
            client.map_window(window).unwrap().check().unwrap();
            window
        };
        let atom = |name: &[u8]| {
            let atom = source.intern_atom(false, name).unwrap();
            atom.reply().unwrap().atom
        };
        let button = |kind| {
            let sent = source.xtest_fake_input(kind, 1, 0, x11rb::NONE, 0, 0, 0);
            sent.unwrap().check().unwrap();
        };
        let owner = |window| {
            source
                .set_selection_owner(window, atom(b"XdndSelection"), x11rb::CURRENT_TIME)
                .unwrap()
                .check()
                .unwrap();
        };
        let (picture, ipc, foreign) = (popup(&source), popup(&source), popup(&other));

        button(BUTTON_PRESS_EVENT);
        assert!(!x.passive_popup(picture), "nothing is being dragged");
        owner(ipc);
        assert!(x.passive_popup(picture));
        assert!(!x.passive_popup(foreign), "another client's popup");
        button(BUTTON_RELEASE_EVENT);
        assert!(!x.passive_popup(picture), "the button is up");
        button(BUTTON_PRESS_EVENT);
        owner(x11rb::NONE);
        assert!(!x.passive_popup(picture), "the drop is done");
        owner(ipc);
        source
            .change_property32(
                PropMode::REPLACE,
                picture,
                atom(b"_NET_WM_WINDOW_TYPE"),
                AtomEnum::ATOM,
                &[atom(b"_NET_WM_WINDOW_TYPE_POPUP_MENU")],
            )
            .unwrap()
            .check()
            .unwrap();
        assert!(!x.passive_popup(picture), "a menu that states its type");
        button(BUTTON_RELEASE_EVENT);
    }

    fn observed_window(display: &str, events: EventMask) -> (RustConnection, Window) {
        let (observer, screen) = RustConnection::connect(Some(display)).unwrap();
        let root = observer.setup().roots[screen].root;
        let window = observer.generate_id().unwrap();
        observer
            .create_window(
                0,
                window,
                root,
                0,
                0,
                50,
                50,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new().event_mask(events),
            )
            .unwrap();
        observer.map_window(window).unwrap();
        observer.get_input_focus().unwrap().reply().unwrap();
        (observer, window)
    }

    #[test]
    fn a_background_click_abandoned_after_its_press_still_releases_the_button() {
        let (_server, display) = private_display();
        let _display = crate::test_env::x11_display(&display);
        let (observer, window) = observed_window(
            &display,
            EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE,
        );

        let action = action::Action::new(Duration::from_secs(60));
        let clicking = {
            let action = action.clone();
            std::thread::spawn(move || {
                let req = Request::new(&action);
                send_click(req, u64::from(window), 10, 10, 12, 1)
            })
        };

        let mut presses = 0;
        let mut releases = 0;
        let deadline = Instant::now() + Duration::from_secs(5);
        while presses < 3 {
            assert!(
                Instant::now() < deadline,
                "background click did not reach its third press"
            );
            while let Some(event) = observer.poll_for_event().unwrap() {
                match event {
                    x11rb::protocol::Event::ButtonPress(_) => presses += 1,
                    x11rb::protocol::Event::ButtonRelease(_) => releases += 1,
                    _ => {}
                }
                if presses == 3 {
                    action.abandon();
                    break;
                }
            }
            if presses < 3 {
                sleep(Duration::from_millis(1));
            }
        }
        clicking.join().unwrap().unwrap_err();

        let deadline = Instant::now() + Duration::from_secs(2);
        while releases < presses && Instant::now() < deadline {
            match observer.poll_for_event().unwrap() {
                Some(x11rb::protocol::Event::ButtonRelease(_)) => releases += 1,
                Some(_) => {}
                None => sleep(Duration::from_millis(1)),
            }
        }
        assert_eq!(releases, presses, "every admitted press needs its release");
    }

    #[test]
    fn a_background_key_abandoned_after_its_press_still_releases_the_key() {
        let (_server, display) = private_display();
        let _display = crate::test_env::x11_display(&display);
        let (observer, window) =
            observed_window(&display, EventMask::KEY_PRESS | EventMask::KEY_RELEASE);

        let action = action::Action::new(Duration::from_secs(60));
        let typing = {
            let action = action.clone();
            std::thread::spawn(move || -> Result<()> {
                let req = Request::new(&action);
                for _ in 0..12 {
                    send_key(req, u64::from(window), "space", &[])?;
                }
                Ok(())
            })
        };

        let mut presses = 0;
        let mut releases = 0;
        let deadline = Instant::now() + Duration::from_secs(5);
        while presses < 3 {
            assert!(
                Instant::now() < deadline,
                "background key did not reach its third press"
            );
            while let Some(event) = observer.poll_for_event().unwrap() {
                match event {
                    x11rb::protocol::Event::KeyPress(_) => presses += 1,
                    x11rb::protocol::Event::KeyRelease(_) => releases += 1,
                    _ => {}
                }
                if presses == 3 {
                    action.abandon();
                    break;
                }
            }
            if presses < 3 {
                sleep(Duration::from_millis(1));
            }
        }
        typing.join().unwrap().unwrap_err();

        let deadline = Instant::now() + Duration::from_secs(2);
        while releases < presses && Instant::now() < deadline {
            match observer.poll_for_event().unwrap() {
                Some(x11rb::protocol::Event::KeyRelease(_)) => releases += 1,
                Some(_) => {}
                None => sleep(Duration::from_millis(1)),
            }
        }
        assert_eq!(releases, presses, "every admitted press needs its release");
    }

    #[test]
    fn a_background_chord_clears_each_modifier_as_it_releases() {
        let (_server, display) = private_display();
        let _display = crate::test_env::x11_display(&display);
        let (observer, window) = observed_window(&display, EventMask::KEY_RELEASE);
        let action = action::Action::new(Duration::from_secs(60));
        let req = Request::new(&action);
        send_key(req, u64::from(window), "a", &["ctrl", "shift", "ctrl"]).unwrap();

        observer.get_input_focus().unwrap().reply().unwrap();
        let mut states = Vec::new();
        while let Some(event) = observer.poll_for_event().unwrap() {
            if let x11rb::protocol::Event::KeyRelease(release) = event {
                states.push(release.state);
            }
        }
        let (ctrl, shift) = (KeyButMask::CONTROL, KeyButMask::SHIFT);
        assert_eq!(
            states,
            [ctrl | shift, ctrl | shift, shift, KeyButMask::default()]
        );
    }

    #[test]
    fn a_background_press_that_fails_to_send_ends_its_hold() {
        let (_server, display) = private_display();
        let _display = crate::test_env::x11_display(&display);
        let action = action::Action::new(Duration::from_secs(60));
        let req = Request::new(&action);
        let (conn, _) = connect_x11_for_input(req).unwrap();
        let mut posted = Posted::new(req, &conn);
        let failed = || Err::<(), _>(x11rb::errors::ConnectionError::UnknownError);
        posted.press([], failed).unwrap_err();
        drop(posted);
        assert!(!action.is_holding());
    }

    #[test]
    fn a_background_release_unread_when_its_call_fails_still_arrives() {
        let (_server, display) = private_display();
        let _display = crate::test_env::x11_display(&display);
        let (observer, window) =
            observed_window(&display, EventMask::KEY_PRESS | EventMask::KEY_RELEASE);
        let root = observer.setup().roots[0].root;
        let target = EventTarget {
            window,
            ..Default::default()
        };
        let key = |kind| target.key(root, kind, 38, KeyButMask::default());

        let action = action::Action::new(Duration::from_secs(60));
        let req = Request::new(&action);
        let (conn, _) = connect_x11_for_input(req).unwrap();
        let mut posted = Posted::new(req, &conn);
        let release = key(KEY_RELEASE_EVENT).into();
        posted
            .press([(window, EventMask::KEY_RELEASE, release)], || {
                conn.send_event(false, window, EventMask::KEY_PRESS, key(KEY_PRESS_EVENT))?;
                conn.flush()
            })
            .unwrap();
        observer.wait_for_event().unwrap();

        // The call fails with its release written, then its caller leaves,
        // all before the server reads the release.
        observer.grab_server().unwrap().check().unwrap();
        posted.release().unwrap();
        conn.flush().unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                sleep(Duration::from_millis(50));
                action.abandon();
                sleep(Duration::from_millis(50));
                observer.ungrab_server().unwrap().check().unwrap();
            });
            drop(posted);
        });
        sleep(Duration::from_millis(50));
        observer.get_input_focus().unwrap().reply().unwrap();
        assert!(matches!(
            observer.poll_for_event().unwrap(),
            Some(x11rb::protocol::Event::KeyRelease(_))
        ));
    }

    #[test]
    fn a_background_release_abandoned_before_its_reply_arrives_once() {
        let (_server, display) = private_display();
        let _display = crate::test_env::x11_display(&display);
        let (observer, window) = observed_window(
            &display,
            EventMask::BUTTON_PRESS
                | EventMask::BUTTON_RELEASE
                | EventMask::KEY_PRESS
                | EventMask::KEY_RELEASE,
        );
        let sends: [fn(Request<'_>, u64) -> Result<()>; 3] = [
            |req, xid| send_click(req, xid, 10, 10, 1, 1),
            |req, xid| send_key(req, xid, "a", &["ctrl"]),
            |req, xid| send_type_text_with_delay(req, xid, "ab", 30),
        ];
        for send in sends {
            let action = action::Action::new(Duration::from_secs(60));
            let sending = {
                let action = action.clone();
                std::thread::spawn(move || send(Request::new(&action), u64::from(window)))
            };
            let mut held = Vec::new();
            let mut note = |event| match event {
                x11rb::protocol::Event::ButtonPress(e) => held.push((e.detail, 1)),
                x11rb::protocol::Event::ButtonRelease(e) => held.push((e.detail, -1)),
                x11rb::protocol::Event::KeyPress(e) => held.push((e.detail, 1)),
                x11rb::protocol::Event::KeyRelease(e) => held.push((e.detail, -1)),
                _ => {}
            };
            note(observer.wait_for_event().unwrap());
            // The grab keeps the server from reading or answering the call, so
            // `stop` finds its release written and unanswered.
            observer.grab_server().unwrap().check().unwrap();
            sleep(Duration::from_millis(300));
            action.abandon();
            sleep(Duration::from_millis(50));
            observer.ungrab_server().unwrap().check().unwrap();
            let _ = sending.join().unwrap();
            sleep(Duration::from_millis(50));
            observer.get_input_focus().unwrap().reply().unwrap();
            while let Some(event) = observer.poll_for_event().unwrap() {
                note(event);
            }
            let mut owed = std::collections::BTreeMap::new();
            for (detail, change) in held {
                *owed.entry(detail).or_insert(0) += change;
            }
            assert!(!owed.is_empty());
            assert!(
                owed.values().all(|&owed| owed == 0),
                "every press needs exactly one release: {owed:?}"
            );
        }
    }
}

#[cfg(test)]
mod spare_keycode_restore_tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};
    use x11rb::protocol::xtest::ConnectionExt as _;
    use x11rb::protocol::Event;
    use x11rb::wrapper::ConnectionExt as _;

    const TEXT: &str = "\u{4e2d}\u{6587}\u{8f93}\u{5165}\u{6cd5}\u{6d4b}\u{8bd5}";

    struct Server(std::process::Child);
    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    #[ignore = "starts its own Xvfb"]
    fn a_client_without_ping_looks_its_spare_keycodes_up_before_they_are_restored() {
        assert_eq!(type_into_a_late_reader(false, SPARE_KEYCODE_IDLE / 3), TEXT);
    }

    #[test]
    #[ignore = "starts its own Xvfb"]
    fn a_client_that_answers_the_ping_before_its_lookups_still_reads_them() {
        assert_eq!(type_into_a_late_reader(true, SPARE_KEYCODE_IDLE / 3), TEXT);
    }

    /// The known limit: nothing proves a client has looked its keys up, so
    /// one slower than the idle window reads the restored keymap.
    #[test]
    #[ignore = "starts its own Xvfb"]
    fn a_client_that_looks_up_after_the_idle_window_reads_no_symbol() {
        let typed = type_into_a_late_reader(false, SPARE_KEYCODE_IDLE * 3);
        assert_eq!(typed, "?".repeat(TEXT.chars().count()));
    }

    fn type_into_a_late_reader(answers_ping: bool, lookup_after: Duration) -> String {
        let mut server = Server(
            Command::new("Xvfb")
                .args(["-displayfd", "1", "-nolisten", "tcp"])
                .stdout(Stdio::piped())
                .spawn()
                .expect("install xvfb to run spare keycode tests"),
        );
        let mut number = String::new();
        BufReader::new(server.0.stdout.take().unwrap())
            .read_line(&mut number)
            .unwrap();
        let display = format!(":{}", number.trim());
        let (reader, screen) = RustConnection::connect(Some(&display)).unwrap();
        let root = reader.setup().roots[screen].root;
        let win = reader.generate_id().unwrap();
        reader
            .create_window(
                0,
                win,
                root,
                0,
                0,
                50,
                50,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new().event_mask(EventMask::KEY_PRESS),
            )
            .unwrap();
        if answers_ping {
            let atom = |name: &str| {
                reader
                    .intern_atom(false, name.as_bytes())
                    .unwrap()
                    .reply()
                    .unwrap()
                    .atom
            };
            let (protocols, ping) = (atom("WM_PROTOCOLS"), atom("_NET_WM_PING"));
            reader
                .change_property32(PropMode::REPLACE, win, protocols, AtomEnum::ATOM, &[ping])
                .unwrap();
        }
        reader.map_window(win).unwrap();
        reader
            .set_input_focus(InputFocus::PARENT, win, 0u32)
            .unwrap();
        reader.get_input_focus().unwrap().reply().unwrap();

        let count = TEXT.chars().count();
        let typed = std::thread::spawn(move || {
            let mut keys = Vec::new();
            let mut ready: Option<Instant> = None;
            let deadline = Instant::now() + Duration::from_secs(5);
            while ready.is_none_or(|at| at.elapsed() < lookup_after) {
                assert!(
                    Instant::now() < deadline,
                    "the reader saw {} of {count} keys and was not ready within 5 s",
                    keys.len()
                );
                let Some(event) = reader.poll_for_event().unwrap() else {
                    sleep(Duration::from_millis(1));
                    continue;
                };
                match event {
                    Event::KeyPress(press) => {
                        keys.push(press.detail);
                        if !answers_ping && keys.len() == count {
                            ready = Some(Instant::now());
                        }
                    }
                    Event::ClientMessage(mut pong) if answers_ping => {
                        pong.response_type = CLIENT_MESSAGE_EVENT;
                        pong.window = root;
                        let mask =
                            EventMask::SUBSTRUCTURE_NOTIFY | EventMask::SUBSTRUCTURE_REDIRECT;
                        reader.send_event(false, root, mask, pong).unwrap();
                        reader.flush().unwrap();
                        if keys.len() == count && ready.is_none() {
                            ready = Some(Instant::now());
                        }
                    }
                    _ => {}
                }
            }
            keys.iter()
                .map(|&keycode| {
                    let keysym = reader
                        .get_keyboard_mapping(keycode, 1)
                        .unwrap()
                        .reply()
                        .unwrap()
                        .keysyms[0];
                    let ch = char::from_u32(keysym.wrapping_sub(0x0100_0000));
                    ch.unwrap_or('?')
                })
                .collect::<String>()
        });

        let (conn, _) = RustConnection::connect(Some(&display)).unwrap();
        let mapping = conn.get_keyboard_mapping(8, 248).unwrap().reply().unwrap();
        let per = mapping.keysyms_per_keycode;
        let batches = x11_text_plan::plan_text_batches(TEXT, per, &mapping.keysyms).unwrap();
        let client = RefCell::new(TextClient::new(Request::default(), &conn, None));
        x11_text_plan::run_planned_batches(
            batches,
            TEXT.chars().count(),
            |bindings| client.borrow_mut().bind_batch(per, bindings),
            |()| {
                client.borrow_mut().wait_after_bind();
                Ok(())
            },
            |key, has_extended| {
                client.borrow_mut().record_recipient(key.keycode);
                let pacing = TypePacing {
                    delay_ms: x11_text_plan::effective_delay_ms(
                        TypePacing::default().delay_ms,
                        has_extended,
                    ),
                };
                assert_eq!(pacing.gap(), DEFAULT_KEY_GAP);
                for kind in [KEY_PRESS_EVENT, KEY_RELEASE_EVENT] {
                    conn.xtest_fake_input(kind, key.keycode, 0, x11rb::NONE, 0, 0, 0)?;
                }
                conn.flush()?;
                client.borrow_mut().borrowed.mark_sent(key.keycode);
                pause_unless_zero(Request::default(), pacing.hold() + pacing.gap());
                Ok(())
            },
            |()| client.borrow_mut().release(),
        )
        .unwrap();

        typed.join().unwrap()
    }
}

#[cfg(test)]
mod xtest_typing_modifier_tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};
    use x11rb::protocol::xtest::ConnectionExt as _;
    use x11rb::protocol::Event;

    struct Server(std::process::Child);
    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn locked(conn: &RustConnection, root: Window) -> bool {
        let mask = conn.query_pointer(root).unwrap().reply().unwrap().mask;
        mask.contains(KeyButMask::LOCK)
    }

    #[test]
    #[ignore = "starts its own Xvfb"]
    fn xtest_typing_keeps_case_under_caps_lock() {
        let mut server = Server(
            Command::new("Xvfb")
                .args(["-displayfd", "1", "-nolisten", "tcp"])
                .stdout(Stdio::piped())
                .spawn()
                .expect("install xvfb to run these tests"),
        );
        let mut number = String::new();
        BufReader::new(server.0.stdout.take().unwrap())
            .read_line(&mut number)
            .unwrap();
        let (conn, screen) = RustConnection::connect(Some(&format!(":{}", number.trim()))).unwrap();
        let root = conn.setup().roots[screen].root;
        let win = conn.generate_id().unwrap();
        conn.create_window(
            0,
            win,
            root,
            0,
            0,
            50,
            50,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new().event_mask(EventMask::KEY_PRESS),
        )
        .unwrap();
        conn.map_window(win).unwrap();
        conn.set_input_focus(InputFocus::PARENT, win, 0u32).unwrap();
        let modmap = conn.get_modifier_mapping().unwrap().reply().unwrap();
        let kpm = modmap.keycodes_per_modifier() as usize;
        let lock = modmap.keycodes[kpm..2 * kpm]
            .iter()
            .copied()
            .find(|&k| k != 0)
            .unwrap();
        for kind in [KEY_PRESS_EVENT, KEY_RELEASE_EVENT] {
            conn.xtest_fake_input(kind, lock, 0, x11rb::NONE, 0, 0, 0)
                .unwrap();
        }
        conn.get_input_focus().unwrap().reply().unwrap();
        assert!(locked(&conn, root));

        type_text_xtest(Request::default(), &conn, "Hello é", TypePacing::default()).unwrap();

        let mapping = conn.get_keyboard_mapping(8, 248).unwrap().reply().unwrap();
        let per = mapping.keysyms_per_keycode as usize;
        let mut typed = String::new();
        while let Some(event) = conn.poll_for_event().unwrap() {
            let Event::KeyPress(press) = event else {
                continue;
            };
            if press.detail == lock {
                continue;
            }
            assert!(!press.state.contains(KeyButMask::LOCK));
            let syms = &mapping.keysyms[(press.detail as usize - 8) * per..];
            let alphabetic = char::from_u32(syms[0]).is_some_and(|c| c.is_ascii_lowercase());
            let shifted = press.state.contains(KeyButMask::SHIFT)
                ^ (alphabetic && press.state.contains(KeyButMask::LOCK));
            if let Some(c) =
                char::from_u32(syms[usize::from(shifted)]).filter(char::is_ascii_graphic)
            {
                typed.push(c);
            }
        }
        assert_eq!(typed, "Hello");
        assert!(locked(&conn, root));
    }

    #[test]
    #[ignore = "starts its own Xvfb"]
    fn abandoned_xtest_typing_turns_caps_lock_back_on() {
        let mut server = Server(
            Command::new("Xvfb")
                .args(["-displayfd", "1", "-nolisten", "tcp"])
                .stdout(Stdio::piped())
                .spawn()
                .expect("install xvfb to run these tests"),
        );
        let mut number = String::new();
        BufReader::new(server.0.stdout.take().unwrap())
            .read_line(&mut number)
            .unwrap();
        let display = format!(":{}", number.trim());
        let _display = crate::test_env::x11_display(&display);
        let (conn, screen) = RustConnection::connect(Some(&display)).unwrap();
        let root = conn.setup().roots[screen].root;
        let modmap = conn.get_modifier_mapping().unwrap().reply().unwrap();
        let kpm = modmap.keycodes_per_modifier() as usize;
        let lock = modmap.keycodes[kpm..2 * kpm]
            .iter()
            .copied()
            .find(|&k| k != 0)
            .unwrap();
        for kind in [KEY_PRESS_EVENT, KEY_RELEASE_EVENT] {
            conn.xtest_fake_input(kind, lock, 0, x11rb::NONE, 0, 0, 0)
                .unwrap();
        }
        conn.get_input_focus().unwrap().reply().unwrap();
        assert!(locked(&conn, root));

        let action = action::Action::new(Duration::from_secs(60));
        let typing = {
            let action = action.clone();
            std::thread::spawn(move || {
                let req = Request::new(&action);
                send_type_text_xtest_paced(req, &"a".repeat(200), TypePacing { delay_ms: 50 })
            })
        };
        let unlocked_by = std::time::Instant::now() + Duration::from_secs(2);
        while locked(&conn, root) {
            assert!(
                std::time::Instant::now() < unlocked_by,
                "the typing never turned Caps Lock off"
            );
            sleep(Duration::from_millis(20));
        }
        action.abandon();
        typing.join().unwrap().unwrap_err();
        assert!(
            locked(&conn, root),
            "the abandoned typing left Caps Lock off"
        );
    }

    /// A display of its own, with a focused window that takes key presses.
    fn focused_window() -> (Server, RustConnection, Window) {
        let mut server = Server(
            Command::new("Xvfb")
                .args(["-displayfd", "1", "-nolisten", "tcp"])
                .stdout(Stdio::piped())
                .spawn()
                .expect("install xvfb to run these tests"),
        );
        let mut number = String::new();
        BufReader::new(server.0.stdout.take().unwrap())
            .read_line(&mut number)
            .unwrap();
        let (conn, screen) = RustConnection::connect(Some(&format!(":{}", number.trim()))).unwrap();
        let root = conn.setup().roots[screen].root;
        let win = conn.generate_id().unwrap();
        conn.create_window(
            0,
            win,
            root,
            0,
            0,
            50,
            50,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new().event_mask(EventMask::KEY_PRESS),
        )
        .unwrap();
        conn.map_window(win).unwrap();
        conn.set_input_focus(InputFocus::PARENT, win, 0u32).unwrap();
        assert!(use_xkb(&conn).unwrap());
        (server, conn, root)
    }

    fn xkb_state(conn: &RustConnection) -> x11rb::protocol::xkb::GetStateReply {
        use x11rb::protocol::xkb::{self, ConnectionExt as _};
        conn.xkb_get_state(xkb::ID::USE_CORE_KBD.into())
            .unwrap()
            .reply()
            .unwrap()
    }

    /// The state of every key press that reached the window.
    fn press_states(conn: &RustConnection) -> Vec<KeyButMask> {
        let mut states = Vec::new();
        while let Some(event) = conn.poll_for_event().unwrap() {
            if let Event::KeyPress(press) = event {
                states.push(press.state);
            }
        }
        states
    }

    #[test]
    #[ignore = "starts its own Xvfb"]
    fn xtest_typing_types_plain_keys_under_latched_and_locked_modifiers() {
        let (_server, conn, _root) = focused_window();
        let control = u16::from(ModMask::CONTROL) as u8;
        let alt = u16::from(ModMask::M1) as u8;
        latch_lock_modifiers(&conn, alt, alt, control, control)
            .unwrap()
            .check()
            .unwrap();
        let before = xkb_state(&conn);
        assert_eq!(u16::from(before.latched_mods) as u8, control);
        assert_eq!(u16::from(before.locked_mods) as u8, alt);

        type_text_xtest(Request::default(), &conn, "cv", TypePacing::default()).unwrap();

        let states = press_states(&conn);
        assert_eq!(states.len(), 2, "{states:?}");
        for state in states {
            assert!(
                !state.intersects(KeyButMask::CONTROL | KeyButMask::MOD1),
                "a typed key carried a modifier: {state:?}"
            );
        }
        let after = xkb_state(&conn);
        assert_eq!(u16::from(after.latched_mods) as u8, control);
        assert_eq!(u16::from(after.locked_mods) as u8, alt);
    }

    #[test]
    #[ignore = "starts its own Xvfb"]
    fn xtest_typing_refuses_while_a_modifier_key_is_held() {
        let (_server, conn, _root) = focused_window();
        let modmap = conn.get_modifier_mapping().unwrap().reply().unwrap();
        let kpm = modmap.keycodes_per_modifier() as usize;
        let control = modmap.keycodes[2 * kpm..3 * kpm]
            .iter()
            .copied()
            .find(|&k| k != 0)
            .unwrap();
        conn.xtest_fake_input(KEY_PRESS_EVENT, control, 0, x11rb::NONE, 0, 0, 0)
            .unwrap();
        conn.get_input_focus().unwrap().reply().unwrap();
        press_states(&conn);

        let error =
            type_text_xtest(Request::default(), &conn, "c", TypePacing::default()).unwrap_err();

        assert_eq!(
            error.to_string(),
            "foreground_unavailable: a modifier key is held, so keys would not type what they \
             say; nothing was typed"
        );
        conn.get_input_focus().unwrap().reply().unwrap();
        assert_eq!(press_states(&conn), []);
        conn.xtest_fake_input(KEY_RELEASE_EVENT, control, 0, x11rb::NONE, 0, 0, 0)
            .unwrap();
    }
}

#[cfg(test)]
mod key_name_alias_tests {
    use super::{
        char_to_keycode_shift, key_name_to_keysym, reserve_spare_keycode, x11_text_plan,
        GetKeyboardMappingReply,
    };

    #[test]
    fn text_batches_types_more_distinct_unmapped_characters_than_spares() {
        use std::cell::RefCell;
        struct Restore<'a>(Vec<u8>, &'a RefCell<Vec<(&'static str, u8)>>);
        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                for &keycode in &self.0 {
                    self.1.borrow_mut().push(("restore", keycode));
                }
            }
        }
        let mapping = GetKeyboardMappingReply {
            keysyms_per_keycode: 2,
            sequence: 0,
            keysyms: vec!['a' as u32, 'A' as u32, 0, 0, 0, 0],
        };
        let text = "a你好你世a世";
        let batches =
            x11_text_plan::plan_text_batches(text, mapping.keysyms_per_keycode, &mapping.keysyms)
                .unwrap();
        let log = RefCell::new(Vec::new());
        x11_text_plan::run_planned_batches(
            batches,
            text.chars().count(),
            |bindings| {
                let mut keycodes = Vec::with_capacity(bindings.len());
                for binding in bindings {
                    log.borrow_mut().push(("remap", binding.keycode));
                    keycodes.push(binding.keycode);
                }
                Ok(Restore(keycodes, &log))
            },
            |_| Ok(()),
            |key, _| {
                log.borrow_mut().push(("send", key.keycode));
                Ok(())
            },
            |_| true,
        )
        .unwrap();
        assert_eq!(
            log.into_inner(),
            [
                ("remap", 10),
                ("remap", 9),
                ("send", 8),
                ("send", 10),
                ("send", 9),
                ("send", 10),
                ("restore", 10),
                ("restore", 9),
                ("remap", 10),
                ("send", 10),
                ("send", 8),
                ("send", 10),
                ("restore", 10),
            ]
        );
    }

    #[test]
    fn spare_keycodes_skip_keycode_8() {
        let mut mapping = GetKeyboardMappingReply {
            keysyms_per_keycode: 2,
            sequence: 0,
            keysyms: vec![0, 0, 0, 0, 'a' as u32, 'A' as u32],
        };
        let mut reserve = || reserve_spare_keycode(&mut mapping, 0x100_4f60, |_, _, _, _| Ok(()));
        assert_eq!(reserve().unwrap().0, 9);
        assert_eq!(
            reserve().unwrap_err().to_string(),
            "no spare keycode available to remap keysym 0x1004F60"
        );
    }

    #[test]
    fn the_virtual_keyboard_warm_up_keycode_is_never_borrowed() {
        let mut keysyms = vec![0; (255 - 8 + 1) * 2];
        let free = |keycode: usize| (keycode - 8) * 2;
        keysyms[free(255)..free(255) + 2].copy_from_slice(&['a' as u32, 'A' as u32]);
        keysyms[..free(247)].fill('b' as u32);
        keysyms[free(249)..free(255)].fill('b' as u32);
        let mut mapping = GetKeyboardMappingReply {
            keysyms_per_keycode: 2,
            sequence: 0,
            keysyms,
        };
        let mut reserve = || reserve_spare_keycode(&mut mapping, 0x100_4f60, |_, _, _, _| Ok(()));
        assert_eq!(reserve().unwrap().0, 247);
        assert!(reserve().is_err());
    }

    #[test]
    fn text_batches_do_not_count_keycode_8_as_spare() {
        let mapping = GetKeyboardMappingReply {
            keysyms_per_keycode: 2,
            sequence: 0,
            keysyms: vec![0, 0, 0, 0, 'a' as u32, 'A' as u32],
        };
        let text = "你好";
        let batches =
            x11_text_plan::plan_text_batches(text, mapping.keysyms_per_keycode, &mapping.keysyms)
                .unwrap();
        let mut events = Vec::new();
        x11_text_plan::run_planned_batches(
            batches,
            text.chars().count(),
            |_| Ok(()),
            |()| Ok(()),
            |key, _| {
                events.push(key.keycode);
                Ok(())
            },
            |()| true,
        )
        .unwrap();
        assert_eq!(events, [9, 9]);
    }

    #[test]
    fn text_batches_reports_progress_when_a_later_batch_fails() {
        let mapping = GetKeyboardMappingReply {
            keysyms_per_keycode: 2,
            sequence: 0,
            keysyms: vec!['a' as u32, 'A' as u32, 0, 0],
        };
        let text = "你a好";
        let batches =
            x11_text_plan::plan_text_batches(text, mapping.keysyms_per_keycode, &mapping.keysyms)
                .unwrap();
        let mut events = Vec::new();
        let mut batch_idx = 0usize;
        let error = x11_text_plan::run_planned_batches(
            batches,
            text.chars().count(),
            |_| {
                let current = batch_idx;
                batch_idx += 1;
                if current == 0 {
                    Ok(())
                } else {
                    anyhow::bail!("keymap changed")
                }
            },
            |()| Ok(()),
            |key, _| {
                events.push(key.keycode);
                Ok(())
            },
            |()| true,
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "typed 2 of 3 characters: keymap changed");
        assert_eq!(events, [9, 8]);
    }

    #[test]
    fn text_batches_stop_before_rebinding_keycodes_the_client_has_not_read() {
        let mapping = GetKeyboardMappingReply {
            keysyms_per_keycode: 2,
            sequence: 0,
            keysyms: vec!['a' as u32, 'A' as u32, 0, 0],
        };
        for (text, result) in [
            ("你", Ok(vec![9])),
            ("你好", Err("typed 1 of 2 characters: the client has not confirmed reading the keys on the spare keycodes the next characters need")),
        ] {
            let batches = x11_text_plan::plan_text_batches(
                text,
                mapping.keysyms_per_keycode,
                &mapping.keysyms,
            )
            .unwrap();
            let mut events = Vec::new();
            let typed = x11_text_plan::run_planned_batches(
                batches,
                text.chars().count(),
                |_| Ok(()),
                |()| Ok(()),
                |key, _| {
                    events.push(key.keycode);
                    Ok(())
                },
                |()| false,
            )
            .map(|()| events)
            .map_err(|error| error.to_string());
            assert_eq!(typed, result.map_err(String::from), "{text}");
        }
    }

    #[test]
    fn shifted_column_glyphs_need_shift_and_base_glyphs_do_not() {
        let per = 2usize;
        let mut keysyms = vec![0u32; (248 - 8 + 1) * per];
        let mut set = |keycode: usize, syms: [u32; 2]| {
            let idx = (keycode - 8) * per;
            keysyms[idx..idx + per].copy_from_slice(&syms);
        };
        set(43, [0x68, 0x48]);
        set(11, [0x32, 0x40]);
        let mapping = GetKeyboardMappingReply {
            keysyms_per_keycode: per as u8,
            sequence: 0,
            keysyms,
        };
        for (ch, keycode, needs_shift) in [
            ('H', 43, true),
            ('@', 11, true),
            ('h', 43, false),
            ('2', 11, false),
        ] {
            assert_eq!(
                char_to_keycode_shift(&mapping, ch as u32),
                Some((keycode, needs_shift)),
                "{ch:?}"
            );
        }
    }

    #[test]
    fn common_key_name_aliases_resolve_to_the_expected_keysym() {
        // Page_Up / Page_Down: the underscore form is the literal X11 keysym
        // name and a common cross-platform prompt spelling; only the
        // no-underscore "pageup"/"pgup" aliases existed before.
        assert_eq!(key_name_to_keysym("Page_Up").unwrap(), 0xFF55);
        assert_eq!(key_name_to_keysym("page_up").unwrap(), 0xFF55);
        assert_eq!(
            key_name_to_keysym("Page_Up").unwrap(),
            key_name_to_keysym("pageup").unwrap()
        );
        assert_eq!(key_name_to_keysym("Page_Down").unwrap(), 0xFF56);
        assert_eq!(
            key_name_to_keysym("Page_Down").unwrap(),
            key_name_to_keysym("pgdn").unwrap()
        );
        // "cmd": common cross-platform prompt name for the Super/Meta/Windows
        // key; must alias to the same keysym as "super"/"meta"/"win".
        assert_eq!(key_name_to_keysym("cmd").unwrap(), 0xFFEB);
        assert_eq!(
            key_name_to_keysym("cmd").unwrap(),
            key_name_to_keysym("super").unwrap()
        );
    }
}

/// A keycode we have *temporarily* rebound to host a keysym that is absent from
/// the current X keyboard map (sparse/headless keymaps such as a minimal
/// Xwayland). On drop it reinstates the keycode's original keysyms so the
/// server's mapping is left exactly as we found it. The remap goes through
/// `XChangeKeyboardMapping` on a spare keycode.
pub(crate) struct RemappedKeycode<'a> {
    req: Request<'a>,
    conn: &'a RustConnection,
    keycode: u8,
    keysyms_per_keycode: u8,
    original_keysyms: Vec<u32>,
    restored: bool,
}

fn write_keymap_runs(conn: &RustConnection, runs: &[x11_text_plan::KeymapRun]) -> Result<()> {
    for run in runs {
        conn.change_keyboard_mapping(
            run.keycode_count,
            run.first_keycode,
            run.keysyms_per_keycode,
            &run.keysyms,
        )?;
    }
    Ok(())
}

fn restore_keymap_runs(
    req: Request<'_>,
    conn: &RustConnection,
    runs: Vec<x11_text_plan::KeymapRun>,
) {
    if runs.is_empty() {
        return;
    }
    let restored = write_keymap_runs(conn, &runs)
        .and_then(|()| conn.get_input_focus().map_err(anyhow::Error::from))
        .and_then(|cookie| cookie.reply().map_err(anyhow::Error::from));
    if restored.is_ok() {
        return;
    }
    let Some(action) = req.abandoned() else {
        return;
    };
    let restore = move |conn: &RustConnection| write_keymap_runs(conn, &runs);
    if let Err(error) = send_abandoned(action, restore) {
        tracing::warn!("restoring borrowed keycodes after an abandoned call failed: {error:#}");
    }
}

impl Drop for RemappedKeycode<'_> {
    fn drop(&mut self) {
        if self.restored {
            return;
        }
        let original = std::mem::take(&mut self.original_keysyms);
        let runs = x11_text_plan::group_restore_runs(vec![(
            self.keycode,
            self.keysyms_per_keycode,
            original,
        )]);
        restore_keymap_runs(self.req, self.conn, runs);
    }
}

/// The spare keycodes one text has borrowed and when it last sent a key on
/// one. They stay bound until [`SPARE_KEYCODE_IDLE`] after that key:
/// `restore` waits out the rest of it and restores them in contiguous runs,
/// and so does dropping this.
pub(crate) struct BorrowedKeycodes<'a> {
    guards: Vec<RemappedKeycode<'a>>,
    last_key: Option<Instant>,
}

impl<'a> BorrowedKeycodes<'a> {
    fn new(guards: Vec<RemappedKeycode<'a>>) -> Self {
        Self {
            guards,
            last_key: None,
        }
    }

    fn push(&mut self, guard: RemappedKeycode<'a>) {
        self.guards.push(guard);
    }

    fn extend(&mut self, guards: Vec<RemappedKeycode<'a>>) {
        self.guards.extend(guards);
    }

    fn is_empty(&self) -> bool {
        self.guards.is_empty()
    }

    fn contains(&self, keycode: u8) -> bool {
        self.guards.iter().any(|guard| guard.keycode == keycode)
    }

    /// A key on `keycode` was just sent.
    fn mark_sent(&mut self, keycode: u8) {
        if self.contains(keycode) {
            self.last_key = Some(Instant::now());
        }
    }

    fn idle_left(&self) -> Duration {
        self.last_key.map_or(Duration::ZERO, |at| {
            SPARE_KEYCODE_IDLE.saturating_sub(at.elapsed())
        })
    }

    fn restore(&mut self) {
        if self.guards.is_empty() {
            self.last_key = None;
            return;
        }
        let idle = self.idle_left();
        if !idle.is_zero() {
            sleep(idle);
        }
        let req = self.guards[0].req;
        let conn = self.guards[0].conn;
        let entries: Vec<(u8, u8, Vec<u32>)> = self
            .guards
            .drain(..)
            .filter_map(|mut guard| {
                if guard.restored {
                    return None;
                }
                guard.restored = true;
                let original = std::mem::take(&mut guard.original_keysyms);
                Some((guard.keycode, guard.keysyms_per_keycode, original))
            })
            .collect();
        self.last_key = None;
        let runs = x11_text_plan::group_restore_runs(entries);
        restore_keymap_runs(req, conn, runs);
    }
}

impl Drop for BorrowedKeycodes<'_> {
    fn drop(&mut self) {
        self.restore();
    }
}

/// Whether a text may borrow `keycode`: every keysym slot is NoSymbol (0) — i.e.
/// completely unused — so borrowing it cannot clobber a real key. Keycode 8 is
/// evdev KEY_RESERVED, which a virtual keyboard cannot send, and the virtual
/// keyboard's warm-up taps its own keycode, so neither is ever borrowed.
fn is_spare_keycode(keycode: usize, keysyms: &[u32]) -> bool {
    x11_text_plan::is_spare_keycode(keycode, keysyms)
}

/// Reserve a fully unused keycode for `keysym`, calling `bind` before updating
/// the local mapping. Returns the keycode and the value produced by `bind`.
fn reserve_spare_keycode<G>(
    mapping: &mut GetKeyboardMappingReply,
    keysym: u32,
    mut bind: impl FnMut(u8, u8, &[u32], &[u32]) -> Result<G>,
) -> Result<(u8, G)> {
    let per = mapping.keysyms_per_keycode as usize;
    if per == 0 {
        bail!("empty keyboard mapping; cannot remap keysym 0x{keysym:X}");
    }

    // Scan high-to-low: high keycodes are far likelier to be free than the
    // low, populated ones.
    let spare = mapping
        .keysyms
        .chunks(per)
        .enumerate()
        .rev()
        .find(|&(i, syms)| is_spare_keycode(8 + i, syms))
        .map(|(i, _)| (8 + i) as u8)
        .ok_or_else(|| anyhow!("no spare keycode available to remap keysym 0x{keysym:X}"))?;

    // Snapshot the original keysyms (all NoSymbol, but capture them so restore is
    // exact regardless), then bind the requested keysym across every column of
    // the borrowed keycode so it resolves irrespective of modifier state/group.
    let idx = (spare as usize - 8) * per;
    let original_keysyms = mapping.keysyms[idx..idx + per].to_vec();
    let new_keysyms = vec![keysym; per];
    let guard = bind(spare, per as u8, &original_keysyms, &new_keysyms)?;
    mapping.keysyms[idx..idx + per].copy_from_slice(&new_keysyms);
    Ok((spare, guard))
}

/// Resolve `keysym` to a keycode usable in a synthetic key event. First scans
/// the existing keyboard mapping; if no keycode emits the keysym (common on
/// sparse headless keymaps like a minimal Xwayland) it borrows a spare keycode
/// and remaps it, returning a guard that restores the original mapping on drop.
/// The guard is `None` when the keysym was already present (no cleanup needed).
fn keycode_for_keysym<'a>(
    req: Request<'a>,
    conn: &'a RustConnection,
    mapping: &mut GetKeyboardMappingReply,
    keysym: u32,
    key: &str,
) -> Result<(u8, Option<RemappedKeycode<'a>>)> {
    let per = mapping.keysyms_per_keycode as usize;
    if per > 0 {
        for (i, syms) in mapping.keysyms.chunks(per).enumerate() {
            if syms.contains(&keysym) {
                return Ok(((8 + i) as u8, None));
            }
        }
    }

    // Not in the map — fall back to remapping a spare keycode.
    let (keycode, guard) = reserve_spare_keycode(mapping, keysym, |spare, per, original, new| {
        let cookie = conn.change_keyboard_mapping(1, spare, per, new)?;
        let guard = RemappedKeycode {
            req,
            conn,
            keycode: spare,
            keysyms_per_keycode: per,
            original_keysyms: original.to_vec(),
            restored: false,
        };
        cookie.check()?;
        Ok(guard)
    })
    .with_context(|| {
        format!("Keysym 0x{keysym:X} not in keyboard map for key '{key}' and no spare keycode could be remapped")
    })?;
    Ok((keycode, Some(guard)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClientSync {
    Confirmed,
    Unsupported,
    Unanswered,
}

struct TextClient<'a> {
    req: Request<'a>,
    conn: &'a RustConnection,
    target: Option<Window>,
    borrowed: BorrowedKeycodes<'a>,
    bound_at: Option<Instant>,
    sent: Vec<Window>,
    unanswered: Vec<Window>,
}

impl<'a> TextClient<'a> {
    fn new(req: Request<'a>, conn: &'a RustConnection, target: Option<Window>) -> Self {
        Self {
            req,
            conn,
            target,
            borrowed: BorrowedKeycodes::new(Vec::new()),
            bound_at: None,
            sent: Vec::new(),
            unanswered: Vec::new(),
        }
    }

    fn adopt_guards(&mut self, guards: Vec<RemappedKeycode<'a>>) {
        if guards.is_empty() {
            return;
        }
        self.borrowed.extend(guards);
        self.bound_at = Some(Instant::now());
    }

    fn bind_batch(&mut self, per: u8, bindings: &[x11_text_plan::SpareBinding]) -> Result<()> {
        if bindings.is_empty() {
            return Ok(());
        }
        let conn = self.conn;
        let runs = x11_text_plan::group_bind_runs(per, bindings);
        let mut by_keycode: HashMap<u8, &x11_text_plan::SpareBinding> =
            bindings.iter().map(|b| (b.keycode, b)).collect();
        let mut cookies = Vec::with_capacity(runs.len());
        for run in &runs {
            let cookie = conn.change_keyboard_mapping(
                run.keycode_count,
                run.first_keycode,
                run.keysyms_per_keycode,
                &run.keysyms,
            )?;
            // Register restore guards immediately after sending each request so
            // a later failure or panic restores every run already queued.
            let start = u16::from(run.first_keycode);
            let end = start + u16::from(run.keycode_count);
            for kc in start..end {
                if let Some(binding) = by_keycode.remove(&(kc as u8)) {
                    self.borrowed.push(RemappedKeycode {
                        req: self.req,
                        conn,
                        keycode: binding.keycode,
                        keysyms_per_keycode: per,
                        original_keysyms: binding.original_keysyms.clone(),
                        restored: false,
                    });
                }
            }
            cookies.push(cookie);
        }
        for cookie in cookies {
            cookie.check()?;
        }
        self.bound_at = Some(Instant::now());
        Ok(())
    }

    /// Sync the current recipient window (and any window focus shifts to while
    /// waiting, up to [`x11_text_plan::MAX_BIND_SYNC_WINDOWS`]) after binding
    /// spare keycodes, then wait out the remainder of
    /// [`SPARE_KEYCODE_BIND_SETTLE`] so secondary X11 connections (such as
    /// Chromium's GTK `GdkDisplay` and `ibus-x11`) also observe
    /// `MappingNotify` before the first key event is emitted.
    fn wait_after_bind(&mut self) {
        let mut synced = Vec::new();
        while synced.len() < x11_text_plan::MAX_BIND_SYNC_WINDOWS {
            let Some(window) = self.recipient() else {
                break;
            };
            if synced.contains(&window) {
                break;
            }
            synced.push(window);
            self.ping(window);
        }
        if let Some(bound_at) = self.bound_at.take() {
            pause_unless_zero(
                self.req,
                SPARE_KEYCODE_BIND_SETTLE.saturating_sub(bound_at.elapsed()),
            );
        }
    }

    fn recipient(&self) -> Option<Window> {
        self.target.or_else(|| {
            let cookie = self.conn.get_input_focus().ok()?;
            cookie.reply().ok().map(|reply| reply.focus)
        })
    }

    fn record_recipient(&mut self, keycode: u8) {
        if !self.borrowed.contains(keycode) {
            return;
        }
        if let Some(window) = self.recipient() {
            if !self.sent.contains(&window) {
                self.sent.push(window);
            }
        }
    }

    fn ping(&mut self, window: Window) {
        if self.unanswered.contains(&window) {
            return;
        }
        if sync_client(self.conn, Some(window)) == ClientSync::Unanswered {
            self.unanswered.push(window);
        }
    }

    fn release(&mut self) -> bool {
        let sent = std::mem::take(&mut self.sent);
        for &window in &sent {
            self.ping(window);
        }
        self.bound_at = None;
        self.borrowed.restore();
        let unanswered = std::mem::take(&mut self.unanswered);
        !sent.iter().any(|window| unanswered.contains(window))
    }
}

impl Drop for TextClient<'_> {
    fn drop(&mut self) {
        self.release();
    }
}

fn sync_client(conn: &RustConnection, window: Option<Window>) -> ClientSync {
    ping_client(conn, window, PING_TIMEOUT)
}

/// Wait until the client of `xid` has handled the input sent to it so far, for
/// at most `cap`.
///
/// A client that cannot prove it gets the whole `cap`: one that does not
/// answer `_NET_WM_PING`, and any window outside native X11, where a ping can
/// overtake input the compositor still holds.
pub(crate) fn settle_client(xid: u64, cap: Duration) {
    settle(xid, cap, client_handled_input);
}

/// [`settle_client`] for pointer input that no key follows, so no input method
/// has to catch up.
fn settle_pointer(xid: u64, cap: Duration) {
    settle(xid, cap, client_dispatched);
}

fn settle(xid: u64, cap: Duration, handled: impl FnOnce(&RustConnection, Window, Instant) -> bool) {
    let until = Instant::now() + cap;
    let handled = crate::desktop::desktop() == crate::desktop::Desktop::X11
        && Window::try_from(xid).is_ok_and(|window| {
            RustConnection::connect(None).is_ok_and(|(conn, _)| handled(&conn, window, until))
        });
    if !handled {
        sleep(until.saturating_duration_since(Instant::now()));
    }
}

fn client_answers(conn: &RustConnection, window: Window, until: Instant) -> bool {
    let left = until.saturating_duration_since(Instant::now());
    ping_client(conn, Some(window), left) == ClientSync::Confirmed
}

/// Two answers prove the client read its events and finished a dispatch turn
/// (see [`required_pings`](crate::x11_focus_ready::required_pings)).
fn client_dispatched(conn: &RustConnection, window: Window, until: Instant) -> bool {
    client_answers(conn, window, until) && client_answers(conn, window, until)
}

/// The client dispatched its input and its input method had time to follow. No
/// X event reports that its input method followed the widget focus, so
/// [`POST_FOCUS_SETTLE`](crate::x11_focus_ready::POST_FOCUS_SETTLE) passes
/// before the third, which covers a uinput event the server read late.
fn client_handled_input(conn: &RustConnection, window: Window, until: Instant) -> bool {
    client_dispatched(conn, window, until) && {
        let left = until.saturating_duration_since(Instant::now());
        sleep(crate::x11_focus_ready::POST_FOCUS_SETTLE.min(left));
        client_answers(conn, window, until)
    }
}

/// The next event on `conn`, or `None` at `until` or on a lost connection.
fn event_before(conn: &RustConnection, until: Instant) -> Option<x11rb::protocol::Event> {
    use std::os::fd::AsRawFd;
    while Instant::now() < until {
        if let Some(event) = conn.poll_for_event().ok()? {
            return Some(event);
        }
        let mut socket = libc::pollfd {
            fd: conn.stream().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ms = until.saturating_duration_since(Instant::now()).as_millis() as i32;
        // SAFETY: the connection outlives this single, initialized pollfd.
        if unsafe { libc::poll(&mut socket, 1, ms + 1) } <= 0 {
            return None;
        }
    }
    None
}

fn ping_client(conn: &RustConnection, window: Option<Window>, timeout: Duration) -> ClientSync {
    let atom = |name: &str| {
        conn.intern_atom(false, name.as_bytes())
            .ok()?
            .reply()
            .ok()
            .map(|reply| reply.atom)
    };
    let (Some(window), Some(protocols), Some(ping)) =
        (window, atom("WM_PROTOCOLS"), atom("_NET_WM_PING"))
    else {
        return ClientSync::Unsupported;
    };
    let Some(window) = ping_window(conn, window, protocols, ping) else {
        return ClientSync::Unsupported;
    };
    let root = conn.setup().roots[0].root;
    let listen = ChangeWindowAttributesAux::new()
        .event_mask(EventMask::STRUCTURE_NOTIFY | EventMask::SUBSTRUCTURE_NOTIFY);
    let serial = PING_SERIAL.fetch_add(1, Ordering::Relaxed).max(1);
    let event = ClientMessageEvent::new(32, window, protocols, [ping, serial, window, 0, 0]);
    if conn.change_window_attributes(root, &listen).is_err()
        || conn
            .send_event(false, window, EventMask::NO_EVENT, event)
            .is_err()
        || conn.flush().is_err()
    {
        return ClientSync::Unanswered;
    }
    let deadline = Instant::now() + timeout;
    while let Some(event) = event_before(conn, deadline) {
        if matches!(event, x11rb::protocol::Event::ClientMessage(pong)
            if pong.type_ == protocols && pong.data.as_data32()[..3] == [ping, serial, window])
        {
            return ClientSync::Confirmed;
        }
    }
    ClientSync::Unanswered
}

fn ping_window(
    conn: &RustConnection,
    focus: Window,
    protocols: Atom,
    ping: Atom,
) -> Option<Window> {
    if focus == x11rb::NONE || focus == u32::from(InputFocus::POINTER_ROOT) {
        return None;
    }
    let client = !conn.setup().resource_id_mask;
    let mut window = focus;
    while window != x11rb::NONE && window & client == focus & client {
        let protocols = conn
            .get_property(false, window, protocols, AtomEnum::ATOM, 0, 64)
            .ok()?
            .reply()
            .ok()?;
        if protocols
            .value32()
            .is_some_and(|mut atoms| atoms.any(|atom| atom == ping))
        {
            return Some(window);
        }
        window = conn.query_tree(window).ok()?.reply().ok()?.parent;
    }
    None
}

fn modifiers_to_state(modifiers: &[&str]) -> KeyButMask {
    let mut state = 0u16;
    for m in modifiers {
        match m.to_lowercase().as_str() {
            "shift" => state |= u16::from(KeyButMask::SHIFT),
            "ctrl" | "control" => state |= u16::from(KeyButMask::CONTROL),
            "alt" | "mod1" => state |= u16::from(KeyButMask::MOD1),
            "super" | "mod4" | "win" | "meta" => state |= u16::from(KeyButMask::MOD4),
            _ => {}
        }
    }
    KeyButMask::from(state)
}

/// Inject text into a Tk window via Tk's `send` command — the Tk-specific
/// override for focus-free writes (Tk has no AT-SPI bridge). Requires the target
/// app to have registered itself with a known name via `tk appname <name>`.
/// Returns Ok(true) if text was sent, Ok(false) if the target isn't reachable
/// (not a Tk app or `wish` unavailable), Err on a send failure.
pub fn inject_tk_send(text: &str) -> Result<bool> {
    use std::io::Write;

    // Escape the text for safe Tcl interpolation (braces for literal strings).
    // Tcl's `send` command: `send <target-app-name> <tcl-command>`.
    // We target "cua-tk-target" (the name the test app registers with) and
    // insert at the entry widget's current cursor position.
    let tcl_text = text
        .replace("\\", "\\\\")
        .replace("{", "\\{")
        .replace("}", "\\}");

    // Tk's `send` is synchronous: it blocks the sender until the *target's* Tcl
    // event loop services the request and replies. If the target is wedged, or
    // the X server refuses `send` (SECURITY ext / xauth mismatch), it can block
    // forever. Guard against that two ways:
    //   1. A Tcl-level `after` timer that force-exits wish if the send hasn't
    //      completed in time. We issue the write with `send -async` so the local
    //      event loop stays live to fire the timer, then `vwait` on a flag.
    //   2. A Rust-level wall-clock kill below, so even a totally wedged wish
    //      (e.g. blocked before reaching the event loop) can't hang the driver.
    let tcl_script = format!(
        r#"set ::done 0
set ::rc 0
after 5000 {{ set ::rc 2; set ::done 1 }}
if {{[catch {{send -async cua-tk-target {{.entry insert insert {{{}}}}}}} err]}} {{
    puts stderr "tk send failed: $err"
    exit 1
}}
after 500 {{ set ::done 1 }}
vwait ::done
if {{$::rc == 2}} {{
    puts stderr "tk send timed out"
    exit 1
}}
exit 0"#,
        tcl_text
    );

    // Try to spawn wish (Tk's shell). If it's not available, this isn't a
    // Tk-based environment and we should fall back to XSendEvent.
    let mut child = match std::process::Command::new("wish")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return Ok(false),
    };

    if let Some(mut stdin) = child.stdin.take() {
        // Ignore write errors: if wish already exited we observe it via wait().
        let _ = stdin.write_all(tcl_script.as_bytes());
        // stdin drops here → EOF, so wish runs the script to completion.
    }

    // Wall-clock backstop: poll for exit and hard-kill if wish overruns the
    // deadline. Guarantees the driver task can never hang on a blocked Tk send,
    // regardless of whether the Tcl-level timer fired.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    let poll = std::time::Duration::from_millis(50);
    let Some(status) = cua_driver_core::process::wait_or_kill(&mut child, deadline, poll)? else {
        return Ok(false);
    };
    if status.success() {
        return Ok(true);
    }
    let mut stderr = String::new();
    if let Some(mut err) = child.stderr.take() {
        use std::io::Read;
        let _ = err.read_to_string(&mut stderr);
    }
    // Target not registered or send timed out → not a usable Tk target; let
    // the caller fall back to XSendEvent.
    let unusable = ["application named", "no registered", "timed out"];
    if unusable.iter().any(|reason| stderr.contains(reason)) {
        return Ok(false);
    }
    anyhow::bail!("wish send failed: {}", stderr);
}

#[cfg(test)]
mod path_tests {
    use super::{
        click_event_target, create_uinput_pointer, guarded_uinput_creation, is_uinput_unavailable,
        modifiers_to_state, mpx_op_guard, normalize_uinput_device_name,
        real_pointer_capabilities_available, sample_function, slave_pointer_name, Polyline,
        EVDEV_UINPUT_NAME_MAX_BYTES, UINPUT_POINTER_SUFFIX,
    };
    use x11rb::protocol::xproto::{EventMask, KeyButMask};

    /// Regression for the `XSetErrorHandler` swap race: every caller that
    /// could swap the process-global X11 error handler while an MPX
    /// operation is mid-swap must take the MPX operation lock first. This
    /// doesn't touch X11 (no display in CI), but proves the lock itself is
    /// exclusive and not reentrant-by-accident: a second `mpx_op_guard` call
    /// blocks until the first is dropped, exactly the property the handler
    /// swap needs to be race-free.
    #[test]
    fn mpx_op_guard_is_mutually_exclusive() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let entered_second = Arc::new(AtomicBool::new(false));
        let mut first = mpx_op_guard(super::Request::default(), "test-a").unwrap();
        let entered_second_clone = entered_second.clone();
        let handle = std::thread::spawn(move || {
            let mut second = mpx_op_guard(super::Request::default(), "test-b").unwrap();
            entered_second_clone.store(true, Ordering::SeqCst);
            second.release("test-b");
        });
        // The second guard cannot have been acquired yet — it is blocked on
        // the lock we are still holding.
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(
            !entered_second.load(Ordering::SeqCst),
            "second guard acquired while the first was still held"
        );
        first.release("test-a");
        drop(first);
        handle.join().unwrap();
        assert!(entered_second.load(Ordering::SeqCst));
    }

    #[test]
    fn synthetic_click_keeps_release_on_press_recipient() {
        let path = [
            (
                10,
                394,
                220,
                EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE,
            ),
            (11, 24, 30, EventMask::BUTTON_PRESS),
            (12, 6, 8, EventMask::BUTTON_RELEASE),
        ];

        assert_eq!(click_event_target(&path), (11, 24, 30));
    }

    #[test]
    fn synthetic_click_uses_deepest_common_target_for_both_events() {
        let path = [
            (
                10,
                394,
                220,
                EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE,
            ),
            (
                11,
                24,
                30,
                EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE,
            ),
            (12, 6, 8, EventMask::NO_EVENT),
        ];

        assert_eq!(click_event_target(&path), (11, 24, 30));
    }

    #[test]
    fn synthetic_click_preserves_recipient_local_coordinates_and_event_fallback() {
        let path = [
            (10, 394, 220, EventMask::BUTTON_PRESS),
            (11, 24, 30, EventMask::NO_EVENT),
            (12, 6, 8, EventMask::NO_EVENT),
        ];

        assert_eq!(click_event_target(&path), (10, 394, 220));
    }

    #[test]
    fn click_modifier_state_combines_canonical_names_and_aliases() {
        let state = modifiers_to_state(&["ctrl", "shift", "meta"]);
        assert!(state.contains(KeyButMask::CONTROL));
        assert!(state.contains(KeyButMask::SHIFT));
        assert!(state.contains(KeyButMask::MOD4));
        assert!(!state.contains(KeyButMask::MOD1));

        assert_eq!(
            modifiers_to_state(&["control", "alt"]),
            KeyButMask::from(u16::from(KeyButMask::CONTROL) | u16::from(KeyButMask::MOD1))
        );
    }

    #[test]
    fn idle_reaper_selects_only_sessions_past_the_ttl() {
        use super::{stale_cursor_ids, MPX_IDLE_TTL};
        let now = std::time::Instant::now();
        let mut last_use = std::collections::HashMap::new();
        last_use.insert("fresh".to_owned(), now);
        last_use.insert(
            "old".to_owned(),
            now - (MPX_IDLE_TTL + std::time::Duration::from_secs(60)),
        );
        last_use.insert("edge".to_owned(), now - MPX_IDLE_TTL);
        let mut stale = stale_cursor_ids(&last_use, now, MPX_IDLE_TTL);
        stale.sort();
        assert_eq!(stale, vec!["edge".to_owned(), "old".to_owned()]);
        assert!(stale_cursor_ids(&std::collections::HashMap::new(), now, MPX_IDLE_TTL).is_empty());
    }

    fn end_session_after_click(pool: &mut super::Mpx, cursor_id: &str, opened: &[u64]) {
        pool.mark_used(cursor_id);
        pool.track_click_popups(cursor_id, opened.iter().copied());
        pool.forget(cursor_id);
    }

    #[test]
    fn a_second_end_leaves_the_master_to_the_pending_popup_waiter() {
        let mut pool = super::mpx();
        let id = "popup-test-double-end";
        end_session_after_click(&mut pool, id, &[0x7fff_0001]);
        let due = pool.popups[id].removal_due;
        assert!(due.is_some());
        pool.forget(id);
        assert_eq!(pool.popups[id].removal_due, due);
        assert!(!pool.last_use.contains_key(id));
    }

    #[test]
    fn an_end_without_tracked_popups_releases_the_master_at_once() {
        let mut pool = super::Mpx::default();
        let id = "popup-test-no-popup";
        end_session_after_click(&mut pool, id, &[]);
        assert!(!pool.popups.contains_key(id));
        assert!(!pool.last_use.contains_key(id));
    }

    #[test]
    fn a_click_that_opens_nothing_keeps_earlier_tracked_popups() {
        let mut pool = super::Mpx::default();
        let id = "popup-test-union";
        pool.track_click_popups(id, [5, 3]);
        pool.track_click_popups(id, []);
        pool.track_click_popups(id, [3, 7]);
        assert_eq!(pool.popups[id].windows, [3, 5, 7]);
    }

    #[test]
    fn reusing_an_ended_session_disowns_its_popup_waiter() {
        let mut pool = super::mpx();
        let id = "popup-test-reuse";
        end_session_after_click(&mut pool, id, &[0x7fff_0003]);
        assert!(pool.popups[id].removal_due.is_some());
        pool.mark_used(id);
        assert!(pool.popups[id].removal_due.is_none());
        pool.forget(id);
        assert!(pool.popups[id].removal_due.is_some());
    }

    #[test]
    fn a_popup_that_remaps_during_the_quiet_wait_holds_the_master_until_the_deadline() {
        use super::{popup_wait_over, MPX_POPUP_QUIET};
        let now = std::time::Instant::now();
        let deadline = now + std::time::Duration::from_secs(60);
        let quiet_elapsed = Some(now - MPX_POPUP_QUIET * 2);
        let mut quiet = quiet_elapsed;
        assert!(!popup_wait_over(Some(true), &mut quiet, deadline));
        assert_eq!(quiet, None);
        assert!(!popup_wait_over(Some(false), &mut quiet, deadline));
        assert!(quiet.is_some());
        let mut quiet = quiet_elapsed;
        assert!(!popup_wait_over(None, &mut quiet, deadline));
        assert_eq!(quiet, None);
        let mut quiet = quiet_elapsed;
        assert!(popup_wait_over(Some(false), &mut quiet, deadline));
        assert!(popup_wait_over(Some(true), &mut None, now));
    }

    #[test]
    fn a_remapped_popup_follows_its_new_live_owner_without_recreating_or_stamping_it() {
        use super::{ClaimedPair, Mpx, PopupOwnerGone};
        let mut pool = Mpx::default();
        let pair = |id| ClaimedPair {
            pointer_id: id,
            keyboard_id: id + 1,
            pointer_name: String::new(),
            added: false,
        };
        pool.track_click_popups("ctx", [90_001, 90_002]);
        assert!(pool.popup_owner(90_001).unwrap_err().is::<PopupOwnerGone>());
        pool.attach("ctx", pair(90), None);
        assert_eq!(pool.popup_owner(90_001).unwrap(), "ctx");
        assert!(pool.popup_owner(90_003).is_err());
        pool.track_click_popups("combo", [90_001]);
        assert_eq!(pool.popups["ctx"].windows, [90_002]);
        assert!(pool.popup_owner(90_001).unwrap_err().is::<PopupOwnerGone>());
        pool.attach("combo", pair(93), None);
        assert_eq!(pool.popup_owner(90_001).unwrap(), "combo");
        assert!(pool.last_use.is_empty());
    }

    #[test]
    fn slave_pointer_name_fits_evdev_uinput_limit() {
        let mut pool = super::Mpx::default();
        for cursor_id in ["m".repeat(200), "cursor-鼠".repeat(50)] {
            let name = slave_pointer_name(&pool.master_pointer_name(&cursor_id));
            assert!(
                name.len() <= 78,
                "evdev 0.12 requires uinput names to be at most 78 bytes, got {}",
                name.len()
            );
        }

        let cursor_id = "same-long-cursor".repeat(20);
        let first = slave_pointer_name(&pool.master_pointer_name(&cursor_id));
        let second = slave_pointer_name(&pool.master_pointer_name(&cursor_id));
        assert_ne!(first, second, "truncation must retain the unique nonce");
        assert!(first.ends_with(UINPUT_POINTER_SUFFIX));
        assert!(second.ends_with(UINPUT_POINTER_SUFFIX));
    }

    #[test]
    fn uinput_name_normalization_covers_byte_boundaries_and_multibyte_text() {
        let exact = "a".repeat(EVDEV_UINPUT_NAME_MAX_BYTES);
        assert_eq!(normalize_uinput_device_name(&exact), exact);

        let overlong_ascii = "a".repeat(EVDEV_UINPUT_NAME_MAX_BYTES + 1);
        assert_eq!(
            normalize_uinput_device_name(&overlong_ascii),
            "a".repeat(EVDEV_UINPUT_NAME_MAX_BYTES)
        );

        let exact_multibyte = format!("{}鼠", "a".repeat(75));
        assert_eq!(exact_multibyte.len(), EVDEV_UINPUT_NAME_MAX_BYTES);
        assert_eq!(
            normalize_uinput_device_name(&exact_multibyte),
            exact_multibyte
        );

        let split_multibyte = format!("{}鼠", "a".repeat(77));
        let normalized = normalize_uinput_device_name(&split_multibyte);
        assert_eq!(normalized, "a".repeat(77));
        assert!(normalized.is_char_boundary(normalized.len()));

        assert_eq!(
            normalize_uinput_device_name("CUA\0pointer\n"),
            "CUA_pointer_"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn uinput_creation_panic_is_contained_and_daemon_worker_remains_usable() {
        let failed = tokio::task::spawn_blocking(|| {
            guarded_uinput_creation::<()>("panic", |_| panic!("synthetic evdev panic"))
        })
        .await
        .expect("the blocking worker must not unwind");
        let error = failed.expect_err("the panic must become an error");
        assert!(is_uinput_unavailable(&error));
        assert!(error.to_string().contains("device creation panicked"));

        let subsequent = tokio::task::spawn_blocking(|| {
            guarded_uinput_creation("subsequent", |name| Ok(name.to_owned()))
        })
        .await
        .expect("the runtime must remain usable after the contained panic")
        .expect("a subsequent device operation must succeed");
        assert_eq!(subsequent, "subsequent");
    }

    #[test]
    fn uinput_creation_error_is_stably_typed() {
        let error =
            guarded_uinput_creation::<()>("failure", |_| anyhow::bail!("permission denied"))
                .expect_err("the injected builder error must be returned");
        assert!(is_uinput_unavailable(&error));
        assert_eq!(
            error.to_string(),
            "Linux uinput device unavailable: permission denied"
        );
    }

    #[test]
    #[ignore = "requires a writable /dev/uinput device"]
    fn real_uinput_accepts_normalized_overlong_multibyte_name() {
        let overlong_name = format!("CUA {}{UINPUT_POINTER_SUFFIX}", "鼠".repeat(100));
        let device = create_uinput_pointer(&overlong_name)
            .expect("normalized device name should create a real uinput pointer");
        drop(device);
    }

    #[test]
    fn real_pointer_capabilities_require_uinput_access() {
        assert!(real_pointer_capabilities_available(
            true, false, true, false
        ));
        assert!(!real_pointer_capabilities_available(
            true, false, false, false
        ));
        assert!(!real_pointer_capabilities_available(
            false, false, true, false
        ));
        assert!(!real_pointer_capabilities_available(
            true, true, true, false
        ));
        assert!(!real_pointer_capabilities_available(
            true, false, true, true
        ));
    }

    #[test]
    fn an_unsafe_hotplug_session_refuses_master_pointer_creation() {
        let error = super::Mpx::default()
            .ensure_master(
                super::Request::default(),
                std::ptr::null_mut(),
                "regression-test",
                true,
            )
            .expect_err("the creation choke point must refuse before touching X11 or uinput");
        assert!(is_uinput_unavailable(&error));
        assert!(error.to_string().contains("delivery_mode='foreground'"));
    }

    #[test]
    fn sample_linear_function() {
        let pts = sample_function("x", 0.0, 10.0, 11).unwrap();
        assert_eq!(pts.len(), 11);
        assert_eq!(pts.first().unwrap(), &(0.0, 0.0));
        assert_eq!(pts.last().unwrap(), &(10.0, 10.0));
        assert!((pts[5].0 - 5.0).abs() < 1e-9 && (pts[5].1 - 5.0).abs() < 1e-9);
    }

    #[test]
    fn sample_affine_and_trig() {
        let pts = sample_function("2*x+1", 0.0, 4.0, 5).unwrap();
        for (x, y) in pts {
            assert!((y - (2.0 * x + 1.0)).abs() < 1e-9);
        }
        // sin(x) parses and yields finite, bounded values.
        let s = sample_function("100+50*sin(x)", 0.0, std::f64::consts::TAU, 40).unwrap();
        assert!(s.iter().all(|(_, y)| (49.9..=150.1).contains(y)));
    }

    #[test]
    fn invalid_expression_errors() {
        assert!(sample_function("x +", 0.0, 1.0, 4).is_err());
        assert!(sample_function("3*z", 0.0, 1.0, 4).is_err()); // unknown var
    }

    #[test]
    fn non_finite_points_are_dropped() {
        // ln(x) is -inf/NaN for x<=0; the finite tail must still sample.
        let pts = sample_function("ln(x)", -2.0, 5.0, 50).unwrap();
        assert!(pts.iter().all(|(_, y)| y.is_finite()));
        assert!(pts.len() >= 2);
    }

    #[test]
    fn cumulative_lengths_and_total() {
        // 3-4-5 triangle then a zero-length repeat.
        let path = [(0, 0), (3, 4), (3, 4)];
        let path = Polyline::new(&path).unwrap();
        assert_eq!(path.distances, [0.0, 5.0, 5.0]);
    }

    #[test]
    fn compositor_samples_preserve_fractional_points_and_reject_empty_paths() {
        assert!(Polyline::new(&[(f64::MAX, 0.0), (-f64::MAX, 0.0)]).is_err());
        assert!(Polyline::new(&[(f64::NAN, 0.0)]).is_err());
        let path = Polyline::new(&[(0.25, 1.5), (0.25, 1.5), (1.25, 1.5)]).unwrap();
        assert_eq!(path.at(0.5), (0.75, 1.5));
        assert!(Polyline::<f64>::new(&[]).is_err());
    }

    #[test]
    fn straight_segment_interpolates_by_fraction() {
        let path = [(0, 0), (10, 0)];
        let path = Polyline::new(&path).unwrap();
        assert_eq!(path.pixel(0.0), (0, 0));
        assert_eq!(path.pixel(0.5), (5, 0));
        assert_eq!(path.pixel(1.0), (10, 0));
    }

    #[test]
    fn multi_segment_follows_arc_length() {
        // L-shape: (0,0)->(10,0)->(10,10), total length 20.
        let path = [(0, 0), (10, 0), (10, 10)];
        let path = Polyline::new(&path).unwrap();
        assert_eq!(path.distances.last(), Some(&20.0));
        // Halfway by arc length lands exactly on the corner.
        assert_eq!(path.pixel(0.5), (10, 0));
        // 3/4 of the way is 5px down the second segment.
        assert_eq!(path.pixel(0.75), (10, 5));
    }

    #[test]
    fn fraction_is_clamped_and_endpoints_exact() {
        let path = [(2, 2), (8, 2), (8, 8)];
        let path = Polyline::new(&path).unwrap();
        // t past the ends clamps to the terminal points (no overshoot).
        assert_eq!(path.pixel(-0.5), (2, 2));
        assert_eq!(path.pixel(2.0), (8, 8));
    }

    #[test]
    fn degenerate_path_returns_last_point() {
        let path = [(5, 5), (5, 5)];
        let path = Polyline::new(&path).unwrap();
        assert_eq!(path.distances.last(), Some(&0.0));
        assert_eq!(path.pixel(0.3), (5, 5));
    }
}

#[cfg(test)]
mod type_pacing_tests {
    use super::*;

    #[test]
    fn default_pacing_is_batched_with_no_pauses() {
        let pacing = TypePacing::default();
        assert!(pacing.is_batched());
        assert_eq!(pacing.hold(), Duration::ZERO);
        assert_eq!(pacing.gap(), Duration::ZERO);
        assert_eq!(TypePacing::requested(None), TypePacing::default());
    }

    #[test]
    fn a_positive_delay_holds_each_key_and_waits() {
        let pacing = TypePacing::requested(Some(30));
        assert!(!pacing.is_batched());
        assert_eq!(pacing.hold(), DEFAULT_KEY_GAP);
        assert_eq!(pacing.gap(), Duration::from_millis(30));
        assert!((1..100).all(|sent| !pacing.batch_boundary(sent)));
    }

    #[test]
    fn batches_sync_with_the_server_every_sixteen_keys() {
        let pacing = TypePacing::default();
        let boundaries: Vec<usize> = (1..=48)
            .filter(|&sent| pacing.batch_boundary(sent))
            .collect();
        assert_eq!(boundaries, vec![16, 32, 48]);
    }

    #[test]
    fn the_delay_is_clamped() {
        let pacing = TypePacing::requested(Some(100_000));
        assert_eq!(pacing.delay_ms, 200);
    }
}

#[cfg(test)]
mod mpx_pool_tests {
    use super::{
        action::{lock, Action},
        classify_orphan_pair, forget_master_pointer, hover, mpx, mpx_op_guard,
        mpx_owner::Owner,
        pair_claimable, pair_holder, release_all_master_pairs, release_runtime_master_pairs,
        ClickPopups, Master, MasterMode, MasterPointerIds, Mpx, OrphanPairAction, PairHolder,
        Request, HELD_MPX_KEYS, UNVERIFIABLE_HOLDER,
    };
    use std::{
        sync::mpsc,
        thread,
        time::{Duration, Instant},
    };

    fn this_process() -> Owner {
        Owner::current().expect("procfs identity")
    }

    #[test]
    fn an_empty_mark_frees_a_pair_and_a_token_names_its_holder() {
        let owner = this_process();
        let name = format!("{} pointer", owner.master_name(1));
        assert_eq!(pair_holder(Some(b""), &name), PairHolder::Free);
        assert_eq!(
            pair_holder(
                Some(owner.holder_token().as_bytes()),
                "CUA anything pointer"
            ),
            PairHolder::Owner(owner.clone())
        );
        // A pair with no mark yet is held by the creator named in its name.
        assert_eq!(pair_holder(None, &name), PairHolder::Owner(owner));
        // Legacy names, foreign masters and unverifiable marks are never ours.
        assert_eq!(
            pair_holder(None, "CUA cursor mp-12-3 pointer"),
            PairHolder::Unknown
        );
        assert_eq!(
            pair_holder(None, "Virtual core pointer"),
            PairHolder::Unknown
        );
        assert_eq!(pair_holder(Some(b"?"), &name), PairHolder::Unknown);
    }

    #[test]
    fn only_free_pairs_and_pairs_whose_holder_is_gone_are_taken() {
        let owner = this_process();
        assert!(pair_claimable(&PairHolder::Free, |_| panic!(
            "free needs no check"
        )));
        assert!(pair_claimable(&PairHolder::Owner(owner.clone()), |_| true));
        assert!(!pair_claimable(&PairHolder::Owner(owner.clone()), |_| {
            false
        }));
        assert!(!pair_claimable(&PairHolder::Unknown, |_| true));
        // This live process's own pair is never taken from under it.
        assert!(!pair_claimable(&PairHolder::Owner(owner.clone()), |held| {
            held.stale_in(&owner)
        }));
    }

    #[test]
    fn only_a_remove_mpx_masters_value_of_1_turns_removal_on() {
        assert_eq!(MasterMode::from_env(Some("1")), MasterMode::Remove);
        for value in [
            None,
            Some(""),
            Some("0"),
            Some("true"),
            Some("yes"),
            Some(" 1"),
        ] {
            assert_eq!(MasterMode::from_env(value), MasterMode::Pool, "{value:?}");
        }
    }

    #[test]
    fn the_startup_reaper_pools_gone_holders_and_with_removal_also_removes_free_pairs_of_gone_creators(
    ) {
        let owner = this_process();
        let held = PairHolder::Owner(owner);
        let unread = || -> bool { panic!("only a free pair under removal reads its creator") };
        for mode in [MasterMode::Pool, MasterMode::Remove] {
            assert!(mode.reaps(&held, |_| true, unread), "{mode:?}");
            assert!(!mode.reaps(&held, |_| false, unread), "{mode:?}");
            assert!(
                !mode.reaps(&PairHolder::Unknown, |_| true, unread),
                "{mode:?}"
            );
        }
        assert!(!MasterMode::Pool.reaps(&PairHolder::Free, |_| true, unread));
        assert!(MasterMode::Remove.reaps(&PairHolder::Free, |_| true, || true));
        assert!(!MasterMode::Remove.reaps(&PairHolder::Free, |_| true, || false));
    }

    #[test]
    fn deferred_orphan_diagnostics_keep_their_messages_and_levels() {
        use std::io::{Read, Seek};
        use OrphanPairAction::*;

        let mut output = tempfile::tempfile().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_target(false)
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(output.try_clone().unwrap())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            let entry = |action| (8, "CUA test pointer".to_owned(), action, None);
            let actions = [
                Free,
                Reap,
                SkipLivePeer,
                SkipForeignDomain,
                SkipUnverifiable,
                SkipUnknownHolder,
            ];
            super::emit_orphan_logs(MasterMode::Pool, actions.into_iter().map(entry).collect());
            super::emit_orphan_logs(
                MasterMode::Remove,
                vec![
                    entry(Reap),
                    (9, "CUA other pointer".into(), Reap, Some("failed".into())),
                ],
            );
        });
        let mut text = String::new();
        output.rewind().unwrap();
        output.read_to_string(&mut text).unwrap();
        let mut lines = text.lines();
        for (level, message) in [
            ("INFO", "returned orphaned Cua MPX master pair to the pool"),
            ("DEBUG", "skipping CUA MPX master pair held by live peer"),
            (
                "DEBUG",
                "skipping CUA MPX master pair held by foreign-domain owner",
            ),
            (
                "DEBUG",
                "skipping CUA MPX master pair with unverifiable live holder mark",
            ),
            (
                "WARN",
                "skipping CUA MPX master pair with unknown or malformed holder",
            ),
            ("INFO", "removed orphaned Cua MPX master pair"),
            ("WARN", "MPX master pair not removed"),
        ] {
            let line = lines.next().expect("missing orphan diagnostic");
            assert_eq!(line.split_whitespace().next(), Some(level), "{line}");
            assert!(line.contains(message), "{line}");
        }
        assert_eq!(lines.next(), None);
    }

    #[test]
    fn orphan_pair_classification_distinguishes_unverifiable_foreign_live_stale_free_and_unknown() {
        let current = Owner::for_test([1; 16], 100, 1000);
        let live_peer = Owner::for_test([1; 16], 101, 2000);
        let stale_peer = Owner::for_test([1; 16], 102, 3000);
        let foreign = Owner::for_test([2; 16], 101, 2000);
        let valid_name = format!("{} pointer", current.master_name(1));
        let unread = || -> bool { panic!("only a free pair under Remove reads its creator") };

        for mode in [MasterMode::Pool, MasterMode::Remove] {
            // Unverifiable holder (`b"?"`) is a live peer whose procfs failed, not unknown garbage.
            let unverifiable_holder = pair_holder(Some(UNVERIFIABLE_HOLDER), &valid_name);
            assert_eq!(unverifiable_holder, PairHolder::Unknown);
            assert_eq!(
                classify_orphan_pair(
                    mode,
                    Some(UNVERIFIABLE_HOLDER),
                    &unverifiable_holder,
                    &current,
                    |_| true,
                    unread,
                ),
                OrphanPairAction::SkipUnverifiable,
                "{mode:?}"
            );

            // Legacy name without mark or malformed non-empty mark -> genuinely unknown.
            let legacy_holder = pair_holder(None, "CUA cursor mp-12-3 pointer");
            assert_eq!(
                classify_orphan_pair(mode, None, &legacy_holder, &current, |_| true, unread),
                OrphanPairAction::SkipUnknownHolder,
                "{mode:?}"
            );
            let malformed_mark = b"v2.corrupt";
            let malformed_holder = pair_holder(Some(malformed_mark), &valid_name);
            assert_eq!(
                classify_orphan_pair(
                    mode,
                    Some(malformed_mark),
                    &malformed_holder,
                    &current,
                    |_| true,
                    unread,
                ),
                OrphanPairAction::SkipUnknownHolder,
                "{mode:?}"
            );

            // Foreign-domain owner is recognized and never misclassified as unknown or live same-domain.
            let foreign_token = foreign.holder_token();
            let foreign_holder = pair_holder(Some(foreign_token.as_bytes()), &valid_name);
            assert_eq!(
                classify_orphan_pair(
                    mode,
                    Some(foreign_token.as_bytes()),
                    &foreign_holder,
                    &current,
                    |_| false,
                    unread,
                ),
                OrphanPairAction::SkipForeignDomain,
                "{mode:?}"
            );

            // Same-domain live peer -> SkipLivePeer; same-domain stale peer -> Reap.
            let live_token = live_peer.holder_token();
            let live_holder = pair_holder(Some(live_token.as_bytes()), &valid_name);
            assert_eq!(
                classify_orphan_pair(
                    mode,
                    Some(live_token.as_bytes()),
                    &live_holder,
                    &current,
                    |_| false,
                    unread,
                ),
                OrphanPairAction::SkipLivePeer,
                "{mode:?}"
            );

            let stale_token = stale_peer.holder_token();
            let stale_holder = pair_holder(Some(stale_token.as_bytes()), &valid_name);
            assert_eq!(
                classify_orphan_pair(
                    mode,
                    Some(stale_token.as_bytes()),
                    &stale_holder,
                    &current,
                    |_| true,
                    unread,
                ),
                OrphanPairAction::Reap,
                "{mode:?}"
            );
        }

        // Free pair: Free in Pool mode; in Remove mode, depends on creator_gone.
        let free_holder = pair_holder(Some(b""), &valid_name);
        assert_eq!(free_holder, PairHolder::Free);
        assert_eq!(
            classify_orphan_pair(
                MasterMode::Pool,
                Some(b""),
                &free_holder,
                &current,
                |_| true,
                unread,
            ),
            OrphanPairAction::Free
        );
        assert_eq!(
            classify_orphan_pair(
                MasterMode::Remove,
                Some(b""),
                &free_holder,
                &current,
                |_| true,
                || false,
            ),
            OrphanPairAction::Free
        );
        assert_eq!(
            classify_orphan_pair(
                MasterMode::Remove,
                Some(b""),
                &free_holder,
                &current,
                |_| true,
                || true,
            ),
            OrphanPairAction::Reap
        );
    }

    fn test_master(pointer_id: i32) -> Master {
        Master {
            ids: MasterPointerIds {
                pointer_id,
                keyboard_id: pointer_id + 1,
            },
            name: format!("CUA test-{pointer_id} pointer"),
            pointer: None,
            keyboard: None,
        }
    }

    fn assert_runtime_empty(prefix: &str) {
        let pool = mpx();
        for id in pool
            .masters
            .keys()
            .chain(pool.last_use.keys())
            .chain(pool.popups.keys())
            .chain(lock(&HELD_MPX_KEYS).iter())
        {
            assert!(!id.starts_with(prefix), "leaked MPX key {id}");
        }
    }

    #[test]
    fn runtime_cleanup_releases_only_its_own_masters_and_popup_waiters() {
        let _display = crate::test_env::unreachable_x11_display();
        let a = crate::registry::build_registry();
        let b = crate::registry::build_registry();
        let id_a = a.runtime_session_key("shared");
        let id_b = b.runtime_session_key("shared");
        for (id, pointer_id) in [(&id_a, 10), (&id_b, 20)] {
            let mut pool = mpx_op_guard(Request::default(), id).unwrap();
            pool.masters.insert(id.clone(), test_master(pointer_id));
            pool.track_click_popups(id, [pointer_id as u64]);
            pool.forget(id);
            assert!(pool.popups[id].removal_due.is_some());
            assert!(lock(&HELD_MPX_KEYS).contains(id));
            drop(pool);

            let hover = hover::hover_key(id);
            let mut pool = mpx_op_guard(Request::default(), &hover).unwrap();
            pool.masters.insert(hover, test_master(pointer_id + 2));
        }
        let prefix_a = a.runtime_session_key("");
        let prefix_b = b.runtime_session_key("");
        {
            let mut pool = mpx();
            pool.last_use
                .insert(a.runtime_session_key("idle"), Instant::now());
            pool.popups
                .entry(a.runtime_session_key("popup"))
                .or_default();
            lock(&HELD_MPX_KEYS).insert(a.runtime_session_key("index-only"));
        }

        release_runtime_master_pairs("");
        drop(crate::registry::build_registry());
        release_runtime_master_pairs(&prefix_a);
        assert_runtime_empty(&prefix_a);
        {
            let pool = mpx();
            let hover = hover::hover_key(&id_b);
            assert_eq!(pool.masters[&id_b].ids.pointer_id, 20);
            assert_eq!(pool.masters[&hover].ids.pointer_id, 22);
            assert!(pool.popups[&id_b].removal_due.is_some());
            assert!(pool.last_use.contains_key(&hover));
            assert!(lock(&HELD_MPX_KEYS).contains(&id_b));
            assert!(lock(&HELD_MPX_KEYS).contains(&hover));
        }
        release_runtime_master_pairs(&prefix_b);
        assert_runtime_empty(&prefix_b);
        drop((a, b));
    }

    // Hold the lock until the operation finishes. The timeout only bounds a regression.
    fn while_mpx_is_busy<T>(operation: impl FnOnce() -> T) -> T {
        let (ready, started) = mpsc::channel();
        let (done, finished) = mpsc::channel();
        let holder = thread::spawn(move || {
            let id = "__cua_runtime_busy:default:hover";
            let mut pool = mpx_op_guard(Request::default(), id).unwrap();
            ready.send(()).unwrap();
            let result = finished.recv_timeout(Duration::from_secs(2));
            pool.release(id);
            result
        });
        started.recv().unwrap();
        let result = operation();
        let _ = done.send(());
        holder
            .join()
            .unwrap()
            .expect("cleanup waited for the MPX lock");
        result
    }

    #[test]
    fn empty_runtime_and_unrelated_session_do_not_wait_for_mpx() {
        while_mpx_is_busy(|| {
            release_runtime_master_pairs("");
            release_runtime_master_pairs("__cua_runtime_unrelated:");
            forget_master_pointer("__cua_runtime_unrelated:default");
            drop(crate::registry::build_registry());
        });
    }

    #[test]
    fn abandoned_worker_cannot_recreate_state_after_runtime_cleanup() {
        let prefix = "__cua_runtime_late:";
        let worker = while_mpx_is_busy(|| {
            let action = Action::new(Duration::from_secs(30));
            let request = action.clone();
            let (ready, started) = mpsc::channel();
            let worker = thread::spawn(move || {
                let req = Request::new(&request);
                ready.send(()).unwrap();
                mpx_op_guard(req, "__cua_runtime_late:default").map(drop)
            });
            started.recv().unwrap();
            action.abandon();
            release_runtime_master_pairs(prefix);
            worker
        });
        assert!(worker.join().unwrap().is_err());
        assert_runtime_empty(prefix);
    }

    #[test]
    fn dropping_an_operation_prunes_all_unacquired_keys() {
        let req = Request::default();
        let first = "__cua_runtime_refused:first";
        let second = "__cua_runtime_refused:second";
        let mut pool = mpx_op_guard(req, first).unwrap();
        pool.track(req, std::iter::once(second)).unwrap();
        for id in [first, second] {
            assert!(pool.last_use.contains_key(id));
            assert!(lock(&HELD_MPX_KEYS).contains(id));
        }
        drop(pool);
        assert_runtime_empty("__cua_runtime_refused:");
        while_mpx_is_busy(|| release_runtime_master_pairs("__cua_runtime_refused:"));
    }

    #[test]
    fn refused_parallel_drag_does_not_delay_runtime_shutdown() {
        let _display = crate::test_env::unreachable_x11_display();
        let wire = crate::registry::build_registry();
        let drags = ["first", "second"].map(|label| {
            (
                wire.runtime_session_key(label),
                super::VirtualPointerDrag {
                    target_window: 1,
                    button: 1,
                    path: vec![(1, 1), (2, 2)],
                    duration_ms: 0,
                    steps: 1,
                },
            )
        });
        assert!(super::send_parallel_virtual_pointer_drags(Request::default(), &drags).is_err());
        assert_runtime_empty(&wire.runtime_session_key(""));
        while_mpx_is_busy(|| wire.shutdown());
    }

    #[test]
    fn dropping_an_operation_keeps_masters_and_popups() {
        let _display = crate::test_env::unreachable_x11_display();
        let req = Request::default();
        let master = "__cua_runtime_kept:master";
        let popup = "__cua_runtime_kept:popup";
        let unused = "__cua_runtime_kept:unused";
        let mut pool = mpx();
        pool.masters.insert(master.into(), test_master(30));
        pool.track_click_popups(popup, [0x1111]);
        drop(pool);

        let mut pool = mpx_op_guard(req, master).unwrap();
        pool.track(req, [popup, unused].into_iter()).unwrap();
        drop(pool);
        let pool = mpx();
        assert!(!pool.last_use.contains_key(unused));
        assert!(!lock(&HELD_MPX_KEYS).contains(unused));
        assert_eq!(pool.masters[master].ids.pointer_id, 30);
        assert_eq!(pool.popups[popup].windows, [0x1111]);
        for id in [master, popup] {
            assert!(pool.last_use.contains_key(id));
            assert!(lock(&HELD_MPX_KEYS).contains(id));
        }
        drop(pool);
        release_runtime_master_pairs("__cua_runtime_kept:");
        assert_runtime_empty("__cua_runtime_kept:");
    }

    #[test]
    fn abandoned_drag_batch_only_discards_unused_keys() {
        let _display = crate::test_env::unreachable_x11_display();
        let action = Action::new(Duration::from_secs(30));
        let req = Request::new(&action);
        let first = "__cua_runtime_batch:first";
        let second = "__cua_runtime_batch:second";
        let mut pool = mpx_op_guard(req, first).unwrap();
        pool.masters.insert(first.into(), test_master(40));
        action.abandon();
        assert!(pool.track(req, [first, second].into_iter()).is_err());
        drop(pool);
        let mut pool = mpx();
        assert!(lock(&HELD_MPX_KEYS).contains(first));
        assert!(!lock(&HELD_MPX_KEYS).contains(second));
        assert!(!pool.last_use.contains_key(second));
        pool.release(first);
        assert!(!lock(&HELD_MPX_KEYS).contains(first));
    }

    #[test]
    fn forgetting_a_session_also_finds_a_hover_only_key() {
        let _display = crate::test_env::unreachable_x11_display();
        let id = "__cua_runtime_hover_only:default";
        let hover = hover::hover_key(id);
        mpx_op_guard(Request::default(), &hover)
            .unwrap()
            .masters
            .insert(hover.clone(), test_master(50));
        assert!(lock(&HELD_MPX_KEYS).contains(&hover));
        forget_master_pointer(id);
        assert_runtime_empty("__cua_runtime_hover_only:");
    }

    #[test]
    fn clear_held_state_and_release_all_handle_empty_pool_and_ignore_popup_waiters() {
        let _display = crate::test_env::unreachable_x11_display();

        let id = "__cua_runtime_exit:idle";
        mpx_op_guard(Request::default(), id)
            .unwrap()
            .masters
            .insert(id.into(), test_master(60));
        let mut local = Mpx::default();
        local.release(id);
        local.clear_held_state("");
        assert!(lock(&HELD_MPX_KEYS).contains(id));
        release_all_master_pairs();
        release_all_master_pairs();
        assert_runtime_empty("__cua_runtime_exit:");

        // Empty masters with stray idle/popup state still clears tracking without opening X11.
        let mut pool = Mpx::default();
        pool.last_use.insert("stray".into(), Instant::now());
        pool.popups.insert(
            "stray".into(),
            ClickPopups {
                windows: vec![0x1111],
                removal_due: Some(Instant::now() + Duration::from_secs(60)),
            },
        );
        pool.clear_held_state("");
        assert!(pool.masters.is_empty());
        assert!(pool.last_use.is_empty());
        assert!(pool.popups.is_empty());

        // Held masters with active popup waiters are released immediately on shutdown.
        let now = Instant::now();
        for (id, pointer_id) in [("session-a", 10), ("session-a:hover", 12)] {
            pool.masters.insert(id.into(), test_master(pointer_id));
            pool.last_use.insert(id.into(), now);
        }
        pool.popups.insert(
            "session-a".into(),
            ClickPopups {
                windows: vec![0x2222, 0x3333],
                removal_due: Some(now + Duration::from_secs(300)),
            },
        );

        pool.clear_held_state("");
        assert!(pool.masters.is_empty());
        assert!(pool.last_use.is_empty());
        assert!(pool.popups.is_empty());
    }

    /// trycua/cua#7325: removing any XI2 master device segfaults every running
    /// Qt 6.5+ client on the display (QTBUG-146876). Only the opt-in removal
    /// may issue one; by default pairs are pooled for the X server's lifetime.
    #[test]
    fn no_code_path_removes_an_xi2_master_device() {
        let forbidden = ["XIRemove", "Master"].concat();
        let shell = ["remove", "-master"].concat();
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut stack = vec![src];
        let mut offenders = Vec::new();
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    let text = std::fs::read_to_string(&path).unwrap();
                    for (line_no, line) in text.lines().enumerate() {
                        let code = line.split("//").next().unwrap_or("");
                        if code.contains(&forbidden) || code.contains(&shell) {
                            offenders.push(format!("{}:{}", path.display(), line_no + 1));
                        }
                    }
                }
            }
        }
        let input = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/input/mod.rs");
        let text = std::fs::read_to_string(&input).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        let body = |head: &str, end: &str| {
            let start = lines
                .iter()
                .position(|line| line.starts_with(head))
                .unwrap();
            let len = lines[start..].iter().position(|line| *line == end).unwrap();
            start + 1..start + len + 2
        };
        let call = ["remove_master_", "pointer("].concat();
        let opt_in = body(&format!("fn {call}"), "}");
        let retire = body("    fn retire(", "    }");
        let calls: Vec<usize> = (1..=lines.len())
            .filter(|&n| lines[n - 1].contains(&call) && !opt_in.contains(&n))
            .collect();
        assert!(
            calls.len() == 1 && retire.contains(&calls[0]),
            "the opt-in removal is called only from MasterMode::retire: {calls:?}"
        );
        offenders.retain(|at| {
            at.rsplit_once(':')
                .filter(|(file, _)| std::path::Path::new(file) == input)
                .and_then(|(_, line)| line.parse::<usize>().ok())
                .is_none_or(|line| !opt_in.contains(&line))
        });
        assert!(
            offenders.is_empty(),
            "XI2 master removal crashes Qt 6.5+ apps (#7325): {offenders:?}"
        );
    }
}
