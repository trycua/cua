// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The permission guide window: one step at a time, in plain words.
//!
//! Shown by the startup gate when the bundled app is missing a permission.
//! It follows the guide window in Cua Spaces (a step, a reason, a button to
//! the right System Settings pane, the + route with the app's path, and,
//! before macOS 27, an app tile to drag into the list), drawn natively with AppKit through raw `objc2::msg_send!`, like
//! `cursor/overlay.rs`.
//!
//! ```text
//! ┌─ Set up Cua Driver ─────────────────────────────┐
//! │ Step 1 of 2                                     │
//! │ Let Cua Driver use your mouse and keyboard      │
//! │ This lets Cua Driver click and type in your     │
//! │ apps when an agent asks it to.                  │
//! │ In System Settings, turn on the switch next to  │
//! │ Cua Driver.                                     │
//! │ ◌ Waiting for the switch to turn on…            │
//! │ [ Open System Settings ]                        │
//! │                                                 │
//! │ If Cua Driver isn't in the list, click + under  │
//! │ it and choose /Applications/CuaDriver.app. Or   │
//! │ drag this into it:                              │
//! │ ┌─────────────────────────────────────────────┐ │
//! │ │ [icon]  Cua Driver                    ✋ Drag │ │
//! │ └─────────────────────────────────────────────┘ │
//! │                                     [ Not Now ] │
//! └─────────────────────────────────────────────────┘
//! ```
//!
//! From macOS 27 the lists refuse a drop, so "Or drag this into it" and the
//! tile show only before 27.
//!
//! A 1 Hz timer reads a fresh status (from a short-lived helper process,
//! see `gate::fresh_status`) when [`PollSchedule`] says a check is due, and
//! feeds it to [`GuideMachine`], which moves
//! to the next step by itself, asks macOS for Screen Recording only once
//! Accessibility is on, and opens the next pane. When both are on it shows
//! "All set. Cua Driver can now use this Mac." and closes itself.
//!
//! ## Docking under System Settings
//!
//! While System Settings has a window, the guide shrinks to what the person
//! needs there and docks under that window's pane, moving with it, as the
//! Cua Spaces guide does:
//!
//! ```text
//! ┌─ System Settings ──┬──────────────────────────────┐
//! │ (sidebar)          │ Accessibility                │
//! │                    │  Cua Driver            [ ◯ ] │
//! └────────────────────┴──────────────────────────────┘
//!                      ┌─ Set up Cua Driver ──────────┐
//!                      │ Let Cua Driver use your …    │
//!                      │ In System Settings, turn on …│
//!                      │ If Cua Driver isn't in the … │
//!                      │ [icon]  Cua Driver   ✋ Drag  │
//!                      └──────────────────────────────┘
//! ```
//!
//! A 30 Hz timer reads System Settings' frame from the window server
//! (`settings_window`; no permission needed) and places the guide with the
//! geometry in `dock`. When System Settings has had no window for a moment,
//! or the guide finishes, the full window comes back where it was.
//!
//! ## Threading
//!
//! Everything here runs on the main thread: `show_modal` is called by the
//! gate before the cursor overlay starts `NSApp.run()`, and `NSTimer`
//! callbacks fire on the main run loop.

use std::cell::RefCell;
use std::ffi::c_void;

use objc2::runtime::{AnyObject, Bool, Sel};
use objc2::{class, msg_send};
use objc2_foundation::{MainThreadMarker, NSPoint, NSRect, NSSize};

use crate::permissions::dock;
use crate::permissions::gate::MissingPermission;
use crate::permissions::guide::{
    self, GuideEffect, GuideMachine, GuideStep, PollCadence, PollSchedule,
};
use crate::permissions::settings_window;
use crate::permissions::status::PermissionsStatus;

// ── Public API ──────────────────────────────────────────────────────────

/// How the guide ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelOutcome {
    /// The person clicked "Not Now" or closed the window. The caller keeps
    /// waiting in the background so a later grant still unblocks.
    Dismissed,
    /// Both switches are on; the window showed "All set" and closed.
    AllGranted,
}

/// What the window does when it needs a fresh status, a permission
/// request, or a System Settings pane. The gate passes the real ones; the
/// preview example passes fixed ones.
pub struct PanelHooks {
    pub status: Box<dyn FnMut() -> PermissionsStatus>,
    pub request: Box<dyn FnMut(MissingPermission)>,
    pub open_settings: Box<dyn FnMut(MissingPermission)>,
}

/// Inputs for [`show_modal`].
pub struct PanelOpts {
    /// The status the gate already read, for the first render.
    pub initial_status: PermissionsStatus,
    /// Permissions the gate already asked macOS for before the window
    /// opened (so they aren't asked twice).
    pub already_requested: Vec<MissingPermission>,
    pub hooks: PanelHooks,
}

/// Whether the guide window can be shown: on by default for the bundled
/// app on the main thread. `CUA_DRIVER_RS_PERMISSIONS_PANEL=0` (or
/// `false` / `no` / `off`) turns it off and keeps the terminal text only.
/// Bare binaries outside an `.app` always use the terminal text: macOS has
/// no app identity to list for them.
pub fn panel_enabled() -> bool {
    if env_off("CUA_DRIVER_RS_PERMISSIONS_PANEL") {
        return false;
    }
    if MainThreadMarker::new().is_none() {
        return false;
    }
    running_inside_app_bundle()
}

/// Show the guide modally. Blocks the main thread until both switches are
/// on, or the person clicks "Not Now" / closes the window. `None` when no
/// window could be shown (no display), so the caller falls back to the
/// terminal text.
pub fn show_modal(opts: PanelOpts) -> Option<PanelOutcome> {
    let _mtm = MainThreadMarker::new().expect("show_modal must be called from the main thread");
    let machine = GuideMachine::new(opts.initial_status, &opts.already_requested);
    unsafe { run_window(machine, opts.hooks) }
}

/// Show only the finished state ("All set…") for a moment, then close.
/// Used when macOS's "Quit & Reopen" restarted the app mid-guide.
pub fn show_finished(hooks: PanelHooks) {
    if MainThreadMarker::new().is_none() {
        return;
    }
    let done = PermissionsStatus {
        accessibility: true,
        screen_recording: true,
    };
    let machine = GuideMachine::new(done, &[]);
    unsafe {
        let _ = run_window(machine, hooks);
    }
}

/// Block the current (main) thread for `seconds` while letting the
/// AppKit run loop process events. Falls back to `thread::sleep` off the
/// main thread.
pub fn pump_run_loop_briefly(seconds: f64) {
    if MainThreadMarker::new().is_none() {
        std::thread::sleep(std::time::Duration::from_secs_f64(seconds.max(0.0)));
        return;
    }
    unsafe {
        let run_loop: *mut AnyObject = msg_send![class!(NSRunLoop), currentRunLoop];
        if run_loop.is_null() {
            std::thread::sleep(std::time::Duration::from_secs_f64(seconds.max(0.0)));
            return;
        }
        let date: *mut AnyObject = msg_send![class!(NSDate), dateWithTimeIntervalSinceNow: seconds];
        if date.is_null() {
            std::thread::sleep(std::time::Duration::from_secs_f64(seconds.max(0.0)));
            return;
        }
        let default_mode = ns_string("NSDefaultRunLoopMode");
        let _: bool = msg_send![run_loop, runMode: default_mode beforeDate: date];
    }
}

// ── Environment ─────────────────────────────────────────────────────────

fn env_off(key: &str) -> bool {
    std::env::var(key)
        .ok()
        .map(|v| {
            let lower = v.to_ascii_lowercase();
            matches!(lower.as_str(), "0" | "false" | "no" | "off")
        })
        .unwrap_or(false)
}

/// The `.app` bundle this executable lives in, if any.
fn app_bundle_path() -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    enclosing_app(&exe)
}

fn enclosing_app(path: &std::path::Path) -> Option<std::path::PathBuf> {
    path.ancestors()
        .find(|p| {
            p.extension().and_then(|e| e.to_str()) == Some("app")
                && p.join("Contents/Info.plist").is_file()
        })
        .map(std::path::Path::to_path_buf)
}

/// The host app as the + button's file picker shows it: its name in Finder,
/// which is the file name rather than the bundle's own name, and its folder.
pub(crate) fn host_app_in_finder() -> Option<(String, std::path::PathBuf)> {
    let bundle = app_bundle_path()?;
    let name = unsafe { finder_name(&bundle) }?;
    Some((name, bundle.parent()?.to_path_buf()))
}

unsafe fn finder_name(path: &std::path::Path) -> Option<String> {
    let manager: *mut AnyObject = msg_send![class!(NSFileManager), defaultManager];
    string_value(msg_send![manager, displayNameAtPath: ns_string(path.to_str()?)])
}

pub(crate) fn host_app_name() -> String {
    app_bundle_path()
        .and_then(|bundle| unsafe { bundle_shown_name(&bundle) })
        .unwrap_or_else(|| guide::APP_NAME.to_owned())
}

unsafe fn bundle_shown_name(bundle: &std::path::Path) -> Option<String> {
    let ns_bundle: *mut AnyObject =
        msg_send![class!(NSBundle), bundleWithPath: ns_string(bundle.to_str()?)];
    if ns_bundle.is_null() {
        return None;
    }
    ["CFBundleDisplayName", "CFBundleName"]
        .into_iter()
        .find_map(|key| {
            let value: *mut AnyObject =
                msg_send![ns_bundle, objectForInfoDictionaryKey: ns_string(key)];
            string_value(value)
        })
}

unsafe fn string_value(value: *mut AnyObject) -> Option<String> {
    if value.is_null() {
        return None;
    }
    let is_string: bool = msg_send![value, isKindOfClass: class!(NSString)];
    if !is_string {
        return None;
    }
    let utf8: *const std::ffi::c_char = msg_send![value, UTF8String];
    if utf8.is_null() {
        return None;
    }
    let text = std::ffi::CStr::from_ptr(utf8)
        .to_string_lossy()
        .trim()
        .to_owned();
    (!text.is_empty()).then_some(text)
}

fn running_inside_app_bundle() -> bool {
    app_bundle_path().is_some()
}

// ── Layout ──────────────────────────────────────────────────────────────
//
// Measured from the top of the content view (AppKit's origin is
// bottom-left, so `rect()` converts). The step rows stack in `ROWS` order and
// grow to fit their words, and the window grows to hold them. The docked
// view does the same with `DOCK_ROWS`.

const WIN_W: f64 = 480.0;
const WIN_H: f64 = 420.0;
const PAD: f64 = 24.0;
const CONTENT_W: f64 = WIN_W - 2.0 * PAD;
const TILE_H: f64 = 60.0;
const ICON: f64 = 36.0;
/// Time between the window's timer ticks.
const TICK: std::time::Duration = std::time::Duration::from_secs(1);
/// Ticks the finished state stays up before the window closes.
const DONE_TICKS: u32 = 2;

/// The step view's rows, top to bottom: the gap above each and the least
/// height it takes. Counter, title, why, how, waiting line, Open System
/// Settings, add hint, drag tile, note.
const ROWS: [(f64, f64); 9] = [
    (20.0, 16.0),
    (4.0, 26.0),
    (6.0, 36.0),
    (6.0, 18.0),
    (10.0, 18.0),
    (12.0, 32.0),
    (24.0, 18.0),
    (4.0, TILE_H),
    (10.0, 32.0),
];
/// Below the last row: a gap, then Not Now 16 pt above the bottom edge.
const BELOW_ROWS: f64 = 20.0 + 32.0 + 16.0;

/// The drag tile's place in `ROWS`.
const TILE_ROW: usize = 7;

/// The docked view's rows, as `ROWS`: title, what to do, add hint, drag
/// tile.
const DOCK_ROWS: [(f64, f64); 4] = [(14.0, 18.0), (4.0, 16.0), (4.0, 16.0), (8.0, TILE_H)];
/// Below the docked view's last row.
const DOCK_BELOW: f64 = 14.0;
/// The drag tile's place in `DOCK_ROWS`.
const DOCK_TILE_ROW: usize = 3;
/// How often the docked guide re-reads where System Settings is, so it
/// moves with the window.
const FOLLOW_INTERVAL: f64 = 1.0 / 30.0;
/// Follow ticks System Settings may be missing (opening, swapping panes)
/// before the guide goes back to its full layout.
const UNDOCK_AFTER_MISSES: u32 = 12;

/// Each row's top and height for the heights its contents need, and the
/// window height that holds them. Without the drag tile its row takes no
/// room.
fn stack(needed: [f64; 9], tile: bool) -> ([(f64, f64); 9], f64) {
    stack_rows(ROWS, needed, (!tile).then_some(TILE_ROW), BELOW_ROWS)
}

/// [`stack`] for the docked view.
fn dock_stack(needed: [f64; 4], tile: bool) -> ([(f64, f64); 4], f64) {
    stack_rows(
        DOCK_ROWS,
        needed,
        (!tile).then_some(DOCK_TILE_ROW),
        DOCK_BELOW,
    )
}

/// Stack `table`'s rows, `skip` taking no room, with `below` under the
/// last one.
fn stack_rows<const N: usize>(
    table: [(f64, f64); N],
    needed: [f64; N],
    skip: Option<usize>,
    below: f64,
) -> ([(f64, f64); N], f64) {
    let mut y = 0.0;
    let mut rows = [(0.0, 0.0); N];
    for (i, (row, ((gap, least), need))) in rows
        .iter_mut()
        .zip(table.into_iter().zip(needed))
        .enumerate()
    {
        if Some(i) == skip {
            *row = (y, 0.0);
            continue;
        }
        y += gap;
        *row = (y, least.max(need.ceil()));
        y += row.1;
    }
    (rows, y + below)
}

fn rect(x: f64, y_from_top: f64, w: f64, h: f64) -> NSRect {
    rect_in(WIN_H, x, y_from_top, w, h)
}

/// [`rect`] in a view `view_h` tall (the docked layout).
fn rect_in(view_h: f64, x: f64, y_from_top: f64, w: f64, h: f64) -> NSRect {
    NSRect {
        origin: NSPoint {
            x,
            y: view_h - y_from_top - h,
        },
        size: NSSize {
            width: w,
            height: h,
        },
    }
}

// ── Window ──────────────────────────────────────────────────────────────

/// Raw view pointers, kept as `usize` (AppKit views are `!Send`; they are
/// only touched on the main thread).
struct Views {
    window: usize,
    step_view: usize,
    done_view: usize,
    docked_view: usize,
    counter: usize,
    title: usize,
    why: usize,
    how: usize,
    note: usize,
    spinner: usize,
    /// The step rows in `ROWS` order.
    rows: [usize; 9],
    /// Whether the drag tile shows (`guide::lists_accept_drops`).
    tile: bool,
    /// Content height, the most either step needs.
    win_h: f64,
    dock_title: usize,
    dock_how: usize,
    /// The docked rows in `DOCK_ROWS` order.
    dock_rows: [usize; 4],
    /// Docked content height, the most either step needs.
    dock_h: f64,
}

struct Session {
    machine: GuideMachine,
    schedule: PollSchedule,
    hooks: PanelHooks,
    views: Views,
    app: String,
    done_ticks: u32,
    dock: DockState,
}

/// Whether the guide is docked under System Settings, and where the full
/// window goes back to when it undocks.
#[derive(Default)]
struct DockState {
    docked: bool,
    misses: u32,
    home: Option<NSRect>,
}

thread_local! {
    static OUTCOME: RefCell<Option<PanelOutcome>> = const { RefCell::new(None) };
    static SESSION: RefCell<Option<Session>> = const { RefCell::new(None) };
    static TILE_BUNDLE: RefCell<Option<std::path::PathBuf>> = const { RefCell::new(None) };
}

fn ptr(u: usize) -> *mut AnyObject {
    u as *mut AnyObject
}

unsafe fn run_window(machine: GuideMachine, hooks: PanelHooks) -> Option<PanelOutcome> {
    // AppKit uses Text Input Sources on this thread from here on.
    crate::input::input_source::main_thread_runs_event_loop();
    crate::ax::main_thread::claim_driver_nsapp();
    let app_name = host_app_name();
    let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
    let _: bool = msg_send![app, setActivationPolicy: 1i64];
    let _: () = msg_send![app, finishLaunching];

    let main_screen: *mut AnyObject = msg_send![class!(NSScreen), mainScreen];
    if main_screen.is_null() {
        return None;
    }

    let content_rect = NSRect {
        origin: NSPoint { x: 0.0, y: 0.0 },
        size: NSSize {
            width: WIN_W,
            height: WIN_H,
        },
    };
    // Titled | Closable.
    let style_mask: u64 = 1 | 2;
    let window: *mut AnyObject = {
        let allocated: *mut AnyObject = msg_send![class!(NSPanel), alloc];
        msg_send![allocated,
            initWithContentRect: content_rect
            styleMask: style_mask
            backing: 2u64
            defer: false
        ]
    };
    if window.is_null() {
        return None;
    }
    let _: () = msg_send![window, setReleasedWhenClosed: false];
    let _: () = msg_send![window, setHidesOnDeactivate: false];
    // Floating, so it stays above System Settings while the person works
    // there.
    let _: () = msg_send![window, setLevel: 3i64];
    let _: () =
        msg_send![window, setTitle: ns_string(&guide::for_app(guide::WINDOW_TITLE, &app_name))];
    let target = target_instance();
    let _: () = msg_send![window, setDelegate: target];

    let content: *mut AnyObject = msg_send![window, contentView];

    // ---- Step view ----
    let step_view = new_view(rect(0.0, 0.0, WIN_W, WIN_H));
    let _: () = msg_send![content, addSubview: step_view];

    let counter = label("", 12.0, false, rect(PAD, 20.0, CONTENT_W, 16.0));
    set_secondary(counter);
    let _: () = msg_send![step_view, addSubview: counter];

    let title = label("", 18.0, true, rect(PAD, 40.0, CONTENT_W, 26.0));
    let _: () = msg_send![step_view, addSubview: title];

    let why = label("", 13.0, false, rect(PAD, 72.0, CONTENT_W, 36.0));
    set_secondary(why);
    let _: () = msg_send![step_view, addSubview: why];

    let how = label("", 13.0, false, rect(PAD, 114.0, CONTENT_W, 18.0));
    let _: () = msg_send![step_view, addSubview: how];

    // Live status: a small spinner while waiting for the switch.
    let spinner: *mut AnyObject = msg_send![class!(NSProgressIndicator), alloc];
    let spinner: *mut AnyObject = msg_send![spinner, initWithFrame: rect(PAD, 144.0, 16.0, 16.0)];
    let _: () = msg_send![spinner, setStyle: 1u64]; // spinning
    let _: () = msg_send![spinner, setControlSize: 1u64]; // small
    let _: () = msg_send![spinner, setIndeterminate: true];
    let _: () = msg_send![spinner, startAnimation: std::ptr::null::<AnyObject>()];
    let _: () = msg_send![step_view, addSubview: spinner];
    let waiting = label(
        guide::WAITING_LINE,
        13.0,
        false,
        rect(PAD + 24.0, 142.0, CONTENT_W - 24.0, 18.0),
    );
    set_secondary(waiting);
    let _: () = msg_send![step_view, addSubview: waiting];

    let open_btn = button(
        guide::OPEN_SETTINGS_BUTTON,
        rect(PAD, 172.0, 200.0, 32.0),
        objc2::sel!(openSettings:),
        target,
    );
    let _: () = msg_send![open_btn, setKeyEquivalent: ns_string("\r")];
    let _: () = msg_send![step_view, addSubview: open_btn];

    let bundle = app_bundle_path();
    let drops = guide::lists_accept_drops(
        crate::tools::health_report::sw_vers_product_version()
            .as_deref()
            .and_then(guide::macos_major),
    );
    let hint = label(
        &guide::add_hint(&app_name, bundle.as_deref(), drops),
        12.0,
        false,
        rect(PAD, 228.0, CONTENT_W, 18.0),
    );
    set_secondary(hint);
    let _: () = msg_send![step_view, addSubview: hint];

    TILE_BUNDLE.with(|cell| *cell.borrow_mut() = bundle.clone());
    let tile = drag_tile(CONTENT_W, bundle.as_deref(), &app_name);
    let _: () = msg_send![tile, setHidden: !drops];
    let _: () = msg_send![step_view, addSubview: tile];

    let note = label("", 11.0, false, rect(PAD, 320.0, CONTENT_W, 32.0));
    set_secondary(note);
    let _: () = msg_send![step_view, addSubview: note];

    let not_now = button(
        guide::NOT_NOW_BUTTON,
        rect(WIN_W - PAD - 110.0, WIN_H - 16.0 - 32.0, 110.0, 32.0),
        objc2::sel!(notNow:),
        target,
    );
    let _: () = msg_send![not_now, setKeyEquivalent: ns_string("\u{1b}")];
    let _: () = msg_send![step_view, addSubview: not_now];

    // ---- Finished view ----
    let done_view = new_view(rect(0.0, 0.0, WIN_W, WIN_H));
    let check: *mut AnyObject = msg_send![class!(NSImageView), alloc];
    let check: *mut AnyObject =
        msg_send![check, initWithFrame: rect((WIN_W - 56.0) / 2.0, 110.0, 56.0, 56.0)];
    let check_img = symbol("checkmark.circle.fill");
    if !check_img.is_null() {
        let config: *mut AnyObject = msg_send![
            class!(NSImageSymbolConfiguration),
            configurationWithPointSize: 48.0_f64
            weight: 0.0_f64
        ];
        let sized: *mut AnyObject = if config.is_null() {
            check_img
        } else {
            msg_send![check_img, imageWithSymbolConfiguration: config]
        };
        let _: () = msg_send![check, setImage: sized];
    }
    let green: *mut AnyObject = msg_send![class!(NSColor), systemGreenColor];
    let _: () = msg_send![check, setContentTintColor: green];
    let _: () = msg_send![done_view, addSubview: check];
    let done_title = label(
        &guide::for_app(guide::DONE_TITLE, &app_name),
        17.0,
        true,
        rect(PAD, 184.0, CONTENT_W, 24.0),
    );
    let done_title_h = needed_height(done_title).max(24.0);
    let _: () = msg_send![done_title, setFrame: rect(PAD, 184.0, CONTENT_W, done_title_h)];
    center_text(done_title);
    let _: () = msg_send![done_view, addSubview: done_title];
    let done_why = label(
        GuideStep::Done.copy().why,
        13.0,
        false,
        rect(PAD, 190.0 + done_title_h, CONTENT_W, 18.0),
    );
    center_text(done_why);
    set_secondary(done_why);
    let _: () = msg_send![done_view, addSubview: done_why];
    let _: () = msg_send![content, addSubview: done_view];

    // ---- Docked view: under System Settings, only what to do there ----
    let docked_view = new_view(rect(0.0, 0.0, WIN_W, WIN_H));
    let _: () = msg_send![docked_view, setHidden: true];
    let dock_title = label("", 13.0, true, rect(PAD, 0.0, CONTENT_W, 18.0));
    let _: () = msg_send![docked_view, addSubview: dock_title];
    let dock_how = label("", 12.0, false, rect(PAD, 0.0, CONTENT_W, 16.0));
    let _: () = msg_send![docked_view, addSubview: dock_how];
    let dock_hint = label(
        &guide::add_hint(&app_name, bundle.as_deref(), drops),
        12.0,
        false,
        rect(PAD, 0.0, CONTENT_W, 16.0),
    );
    set_secondary(dock_hint);
    let _: () = msg_send![docked_view, addSubview: dock_hint];
    let dock_tile = drag_tile(CONTENT_W, bundle.as_deref(), &app_name);
    let _: () = msg_send![dock_tile, setHidden: !drops];
    let _: () = msg_send![docked_view, addSubview: dock_tile];
    let _: () = msg_send![content, addSubview: docked_view];

    let mut views = Views {
        window: window as usize,
        step_view: step_view as usize,
        done_view: done_view as usize,
        docked_view: docked_view as usize,
        counter: counter as usize,
        title: title as usize,
        why: why as usize,
        how: how as usize,
        note: note as usize,
        spinner: spinner as usize,
        rows: [
            counter, title, why, how, waiting, open_btn, hint, tile, note,
        ]
        .map(|v| v as usize),
        tile: drops,
        win_h: WIN_H,
        dock_title: dock_title as usize,
        dock_how: dock_how as usize,
        dock_rows: [dock_title, dock_how, dock_hint, dock_tile].map(|v| v as usize),
        dock_h: 0.0,
    };
    // Tall enough for either step, so the window keeps its size between them.
    for step in [GuideStep::Accessibility, GuideStep::ScreenRecording] {
        set_words(&views, step, &app_name);
        views.win_h = views
            .win_h
            .max(stack(views.rows.map(|v| needed_height(ptr(v))), views.tile).1);
        views.dock_h = views
            .dock_h
            .max(dock_stack(views.dock_rows.map(|v| needed_height(ptr(v))), views.tile).1);
    }
    // Not Now and the finished view keep their place from the bottom.
    for view in [step_view, done_view] {
        // NSViewWidthSizable | NSViewHeightSizable.
        let _: () = msg_send![view, setAutoresizingMask: 2u64 | 16u64];
    }
    let _: () =
        msg_send![docked_view, setFrame: rect_in(views.dock_h, 0.0, 0.0, WIN_W, views.dock_h)];
    let _: () = msg_send![window, setContentSize: NSSize { width: WIN_W, height: views.win_h }];
    render(&views, machine.step(), &app_name, false);
    OUTCOME.with(|cell| *cell.borrow_mut() = None);
    let views_h = views.win_h;
    SESSION.with(|cell| {
        *cell.borrow_mut() = Some(Session {
            machine,
            schedule: PollSchedule::new(PollCadence::INTERACTIVE, std::time::Instant::now()),
            hooks,
            views,
            app: app_name,
            done_ticks: 0,
            dock: DockState::default(),
        })
    });

    // Top left of the screen while System Settings is closed; `follow`
    // docks the guide under System Settings once it is open.
    let visible: NSRect = msg_send![main_screen, visibleFrame];
    let _: () = msg_send![window, setFrameOrigin: guide_origin(visible, views_h)];
    let _: () = msg_send![window, makeKeyAndOrderFront: std::ptr::null::<AnyObject>()];
    let _: () = msg_send![window, orderFrontRegardless];
    let _: () = msg_send![app, activateIgnoringOtherApps: true];

    let timer = schedule_timer(target, TICK.as_secs_f64(), objc2::sel!(pollTick:));
    let follow_timer = schedule_timer(target, FOLLOW_INTERVAL, objc2::sel!(followTick:));
    // Run one tick now so a pending request goes out without a 1 s delay.
    tick();
    follow();
    if OUTCOME.with(|cell| cell.borrow().is_none()) {
        let _main_loop = crate::ax::main_thread::enter_main_loop();
        let _: i64 = msg_send![app, runModalForWindow: window];
    }
    let _: () = msg_send![timer, invalidate];
    let _: () = msg_send![follow_timer, invalidate];
    let _: () = msg_send![window, setDelegate: std::ptr::null::<AnyObject>()];

    let outcome = OUTCOME
        .with(|cell| *cell.borrow())
        .unwrap_or(PanelOutcome::Dismissed);
    SESSION.with(|cell| *cell.borrow_mut() = None);
    TILE_BUNDLE.with(|cell| *cell.borrow_mut() = None);
    let _: () = msg_send![window, orderOut: std::ptr::null::<AnyObject>()];
    Some(outcome)
}

/// Top left of `visible`. System Settings opens centred with its app list
/// and switches in its right half, so the guide stays clear of them.
fn guide_origin(visible: NSRect, win_h: f64) -> NSPoint {
    NSPoint {
        x: visible.origin.x + 24.0,
        y: visible.origin.y + visible.size.height - win_h - 48.0,
    }
}

/// Draw `step`: the step's words, or the finished view.
unsafe fn render(views: &Views, step: GuideStep, app: &str, docked: bool) {
    show_layout(views, step, docked);
    if step == GuideStep::Done {
        return;
    }
    set_words(views, step, app);
    let (rows, _) = stack(views.rows.map(|v| needed_height(ptr(v))), views.tile);
    for (&view, (y, h)) in views.rows.iter().zip(rows) {
        let mut frame: NSRect = msg_send![ptr(view), frame];
        frame.origin.y = views.win_h - y - h;
        frame.size.height = h;
        let _: () = msg_send![ptr(view), setFrame: frame];
    }
    let (waiting_y, _) = rows[4];
    let _: () = msg_send![ptr(views.spinner), setFrameOrigin: NSPoint {
        x: PAD,
        y: views.win_h - waiting_y - 2.0 - 16.0,
    }];
    let (rows, _) = dock_stack(views.dock_rows.map(|v| needed_height(ptr(v))), views.tile);
    for (&view, (y, h)) in views.dock_rows.iter().zip(rows) {
        let mut frame: NSRect = msg_send![ptr(view), frame];
        frame.origin.y = views.dock_h - y - h;
        frame.size.height = h;
        let _: () = msg_send![ptr(view), setFrame: frame];
    }
}

/// Put `step`'s words in the step view's labels.
unsafe fn set_words(views: &Views, step: GuideStep, app: &str) {
    let copy = step.copy();
    let _: () = msg_send![ptr(views.counter), setStringValue: ns_string(copy.counter)];
    let _: () =
        msg_send![ptr(views.title), setStringValue: ns_string(&guide::for_app(copy.title, app))];
    let _: () =
        msg_send![ptr(views.why), setStringValue: ns_string(&guide::for_app(copy.why, app))];
    let _: () =
        msg_send![ptr(views.how), setStringValue: ns_string(&guide::for_app(copy.how, app))];
    let _: () =
        msg_send![ptr(views.note), setStringValue: ns_string(&guide::for_app(copy.note, app))];
    let _: () = msg_send![ptr(views.dock_title), setStringValue: ns_string(&guide::for_app(copy.title, app))];
    let _: () =
        msg_send![ptr(views.dock_how), setStringValue: ns_string(&guide::for_app(copy.how, app))];
    let _: () = msg_send![ptr(views.window), setTitle: ns_string(&guide::for_app(guide::WINDOW_TITLE, app))];
}

// ── Docking under System Settings ────────────────────────────────────────

/// One follow step: dock under System Settings while it has a window, move
/// with it, and go back to the full layout once it has been gone for a
/// moment or the guide has finished.
fn follow() {
    SESSION.with(|cell| {
        let mut guard = cell.borrow_mut();
        let Some(session) = guard.as_mut() else {
            return;
        };
        let step = session.machine.step();
        let finished = step == GuideStep::Done;
        let settings = if finished {
            None
        } else {
            settings_window::frame()
        };
        unsafe {
            match settings {
                Some(settings) => {
                    session.dock.misses = 0;
                    place_docked(&session.views, &mut session.dock, settings, step);
                }
                None if session.dock.docked => {
                    session.dock.misses += 1;
                    if finished || session.dock.misses >= UNDOCK_AFTER_MISSES {
                        undock(&session.views, &mut session.dock, step);
                    }
                }
                None => {}
            }
        }
    });
}

unsafe fn place_docked(
    views: &Views,
    dock_state: &mut DockState,
    settings: dock::Rect,
    step: GuideStep,
) {
    let window = ptr(views.window);
    if !dock_state.docked {
        let home: NSRect = msg_send![window, frame];
        dock_state.home = Some(home);
        dock_state.docked = true;
        show_layout(views, step, true);
        let _: () = msg_send![window, setMovable: false];
    }
    let screens = settings_window::screens();
    let Some(screen) = dock::screen_for(settings, &screens).or_else(|| screens.first().copied())
    else {
        return;
    };
    let size = window_size_for_content(window, WIN_W, views.dock_h);
    let target = dock::docked_frame(settings, screen.visible, size.width, size.height);
    let target = NSRect {
        origin: NSPoint {
            x: target.x,
            y: target.y,
        },
        size,
    };
    let current: NSRect = msg_send![window, frame];
    if !same_rect(current, target) {
        let _: () = msg_send![window, setFrame: target display: true];
    }
}

unsafe fn undock(views: &Views, dock_state: &mut DockState, step: GuideStep) {
    let window = ptr(views.window);
    dock_state.docked = false;
    dock_state.misses = 0;
    show_layout(views, step, false);
    let size = window_size_for_content(window, WIN_W, views.win_h);
    let current: NSRect = msg_send![window, frame];
    let origin = dock_state
        .home
        .take()
        .map_or(current.origin, |home| home.origin);
    let _: () = msg_send![window, setFrame: NSRect { origin, size } display: true];
    let _: () = msg_send![window, setMovable: true];
}

/// Show the docked layout, or the full window's step or finished view.
unsafe fn show_layout(views: &Views, step: GuideStep, docked: bool) {
    let done = step == GuideStep::Done;
    let _: () = msg_send![ptr(views.docked_view), setHidden: !docked];
    let _: () = msg_send![ptr(views.step_view), setHidden: docked || done];
    let _: () = msg_send![ptr(views.done_view), setHidden: docked || !done];
}

unsafe fn window_size_for_content(window: *mut AnyObject, width: f64, height: f64) -> NSSize {
    let content = NSRect {
        origin: NSPoint { x: 0.0, y: 0.0 },
        size: NSSize { width, height },
    };
    let frame: NSRect = msg_send![window, frameRectForContentRect: content];
    frame.size
}

fn same_rect(a: NSRect, b: NSRect) -> bool {
    (a.origin.x - b.origin.x).abs() < 0.5
        && (a.origin.y - b.origin.y).abs() < 0.5
        && (a.size.width - b.size.width).abs() < 0.5
        && (a.size.height - b.size.height).abs() < 0.5
}

// ── Timer, buttons, window close ─────────────────────────────────────────

unsafe fn schedule_timer(target: *mut AnyObject, interval: f64, selector: Sel) -> *mut AnyObject {
    // `runModalForWindow:` runs the loop in NSModalPanelRunLoopMode, which a
    // default-scheduled timer never fires in, so add it to that mode.
    let timer: *mut AnyObject = msg_send![class!(NSTimer),
        timerWithTimeInterval: interval
        target: target
        selector: selector
        userInfo: std::ptr::null::<AnyObject>()
        repeats: true
    ];
    let run_loop: *mut AnyObject = msg_send![class!(NSRunLoop), currentRunLoop];
    let _: () = msg_send![run_loop, addTimer: timer forMode: ns_string("NSModalPanelRunLoopMode")];
    timer
}

/// One status check: feed the machine, apply its effects, and close a
/// moment after the finished state shows.
fn tick() {
    let mut finish = false;
    SESSION.with(|cell| {
        let mut guard = cell.borrow_mut();
        let Some(session) = guard.as_mut() else {
            return;
        };
        if session.machine.step() == GuideStep::Done {
            session.done_ticks += 1;
            finish = session.done_ticks >= DONE_TICKS;
            return;
        }
        // Ticks land about a second apart, so count a check due within half
        // a tick as due now.
        let now = std::time::Instant::now();
        if session.schedule.wait(now) > TICK / 2 {
            return;
        }
        let status = (session.hooks.status)();
        session.schedule.checked(now);
        let effects = session.machine.on_status(status);
        if !effects.is_empty() {
            session.schedule.note_activity(now);
        }
        for effect in effects {
            match effect {
                GuideEffect::Show(step) => unsafe {
                    if step == GuideStep::ScreenRecording {
                        guide::write_resume_marker();
                    }
                    if step == GuideStep::Done && session.dock.docked {
                        undock(&session.views, &mut session.dock, step);
                    }
                    render(&session.views, step, &session.app, session.dock.docked);
                },
                GuideEffect::Request(permission) => {
                    if permission == MissingPermission::ScreenRecording {
                        guide::write_resume_marker();
                    }
                    (session.hooks.request)(permission);
                }
                GuideEffect::OpenSettings(permission) => {
                    (session.hooks.open_settings)(permission);
                }
            }
        }
    });
    if finish {
        OUTCOME.with(|cell| *cell.borrow_mut() = Some(PanelOutcome::AllGranted));
        stop_modal();
    }
}

extern "C" fn on_poll_tick(_this: *mut AnyObject, _cmd: Sel, _timer: *mut AnyObject) {
    // Never let a panic hang the window: close it instead.
    if std::panic::catch_unwind(tick).is_err() {
        eprintln!("[cua-driver] permission guide check failed; closing the guide");
        OUTCOME.with(|cell| *cell.borrow_mut() = Some(PanelOutcome::Dismissed));
        stop_modal();
    }
}

extern "C" fn on_follow_tick(_this: *mut AnyObject, _cmd: Sel, _timer: *mut AnyObject) {
    // Following System Settings is a convenience: if it fails, leave the
    // guide where it is rather than closing it.
    if std::panic::catch_unwind(follow).is_err() {
        eprintln!("[cua-driver] permission guide could not follow System Settings");
    }
}

extern "C" fn on_open_settings(_this: *mut AnyObject, _cmd: Sel, _sender: *mut AnyObject) {
    SESSION.with(|cell| {
        if let Some(session) = cell.borrow_mut().as_mut() {
            if let Some(permission) = session.machine.step().permission() {
                session.schedule.note_activity(std::time::Instant::now());
                (session.hooks.open_settings)(permission);
            }
        }
    });
}

fn dismiss_guide() {
    OUTCOME.with(|cell| {
        let mut outcome = cell.borrow_mut();
        if outcome.is_none() {
            *outcome = Some(PanelOutcome::Dismissed);
        }
    });
    stop_modal();
}

extern "C" fn on_not_now(_this: *mut AnyObject, _cmd: Sel, _sender: *mut AnyObject) {
    dismiss_guide();
}

extern "C" fn on_window_should_close(
    _this: *mut AnyObject,
    _cmd: Sel,
    _window: *mut AnyObject,
) -> Bool {
    // Use the same dismissal path as Not Now. The panel is hidden after
    // runModalForWindow: returns, outside AppKit's close-button dispatch.
    dismiss_guide();
    Bool::NO
}

extern "C" fn on_window_will_close(
    _this: *mut AnyObject,
    _cmd: Sel,
    _notification: *mut AnyObject,
) {
    dismiss_guide();
}

/// End the modal loop. `stopModal` from a timer only takes effect on the
/// next event, so post an empty one to wake the loop.
fn stop_modal() {
    unsafe {
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        let _: () = msg_send![app, stopModal];
        // NSEventTypeApplicationDefined = 15.
        let event: *mut AnyObject = msg_send![class!(NSEvent),
            otherEventWithType: 15u64
            location: NSPoint { x: 0.0, y: 0.0 }
            modifierFlags: 0u64
            timestamp: 0.0_f64
            windowNumber: 0i64
            context: std::ptr::null::<AnyObject>()
            subtype: 0i16
            data1: 0i64
            data2: 0i64
        ];
        if !event.is_null() {
            let _: () = msg_send![app, postEvent: event atStart: true];
        }
    }
}

unsafe fn target_instance() -> *mut AnyObject {
    let cls = target_class();
    let inst: *mut AnyObject = msg_send![cls, alloc];
    msg_send![inst, init]
}

/// `CuaDriverPermissionGuideTarget`: button actions, the timer, and the
/// window delegate. Registered once per process.
fn target_class() -> &'static objc2::runtime::AnyClass {
    use objc2::declare::ClassBuilder;
    use std::sync::OnceLock;

    static CLASS: OnceLock<&'static objc2::runtime::AnyClass> = OnceLock::new();
    CLASS.get_or_init(|| {
        let mut builder = ClassBuilder::new("CuaDriverPermissionGuideTarget", class!(NSObject))
            .expect("CuaDriverPermissionGuideTarget already registered");
        unsafe {
            builder.add_method(
                objc2::sel!(openSettings:),
                on_open_settings as extern "C" fn(_, _, _),
            );
            builder.add_method(objc2::sel!(notNow:), on_not_now as extern "C" fn(_, _, _));
            builder.add_method(
                objc2::sel!(pollTick:),
                on_poll_tick as extern "C" fn(_, _, _),
            );
            builder.add_method(
                objc2::sel!(followTick:),
                on_follow_tick as extern "C" fn(_, _, _),
            );
            builder.add_method(
                objc2::sel!(windowShouldClose:),
                on_window_should_close as extern "C" fn(_, _, _) -> _,
            );
            builder.add_method(
                objc2::sel!(windowWillClose:),
                on_window_will_close as extern "C" fn(_, _, _),
            );
        }
        builder.register()
    })
}

// ── The draggable app tile ───────────────────────────────────────────────
//
// A plain card (same border all round) with the app's icon and name. A
// drag puts the app bundle's file URL on the pasteboard, which System
// Settings' privacy lists accept, the same as dragging the app from Finder.

unsafe fn drag_tile(width: f64, bundle: Option<&std::path::Path>, app: &str) -> *mut AnyObject {
    let name_w = width - ICON - 120.0;
    let name = label(
        &guide::for_app(guide::TILE_NAME, app),
        15.0,
        false,
        rect(0.0, 0.0, name_w, 20.0),
    );
    let name_h = needed_height(name).max(20.0);
    let height = TILE_H.max(name_h + 24.0);
    let cls = tile_class();
    let tile: *mut AnyObject = msg_send![cls, alloc];
    let tile: *mut AnyObject = msg_send![tile, initWithFrame: rect(PAD, 0.0, width, height)];
    let _: () = msg_send![tile, setWantsLayer: true];
    let layer: *mut AnyObject = msg_send![tile, layer];
    if !layer.is_null() {
        let _: () = msg_send![layer, setCornerRadius: 10.0_f64];
        let _: () = msg_send![layer, setBorderWidth: 1.0_f64];
        let border: *mut AnyObject = msg_send![class!(NSColor), separatorColor];
        let border_cg: CGColorRef = msg_send![border, CGColor];
        let _: () = msg_send![layer, setBorderColor: border_cg];
        let fill: *mut AnyObject = msg_send![class!(NSColor), controlBackgroundColor];
        let fill_cg: CGColorRef = msg_send![fill, CGColor];
        let _: () = msg_send![layer, setBackgroundColor: fill_cg];
    }

    let icon_view: *mut AnyObject = msg_send![class!(NSImageView), alloc];
    let icon_frame = NSRect {
        origin: NSPoint {
            x: 12.0,
            y: (height - ICON) / 2.0,
        },
        size: NSSize {
            width: ICON,
            height: ICON,
        },
    };
    let icon_view: *mut AnyObject = msg_send![icon_view, initWithFrame: icon_frame];
    let icon = app_icon(bundle);
    if !icon.is_null() {
        let _: () = msg_send![icon_view, setImage: icon];
    }
    let _: () = msg_send![tile, addSubview: icon_view];

    let _: () = msg_send![name, setFrame: NSRect {
        origin: NSPoint {
            x: 12.0 + ICON + 12.0,
            y: (height - name_h) / 2.0,
        },
        size: NSSize {
            width: name_w,
            height: name_h,
        },
    }];
    let _: () = msg_send![tile, addSubview: name];

    let hand: *mut AnyObject = msg_send![class!(NSImageView), alloc];
    let hand: *mut AnyObject = msg_send![hand, initWithFrame: NSRect {
        origin: NSPoint { x: width - 46.0, y: height / 2.0 - 2.0 },
        size: NSSize { width: 20.0, height: 20.0 },
    }];
    let hand_img = symbol("hand.draw");
    if !hand_img.is_null() {
        let _: () = msg_send![hand, setImage: hand_img];
    }
    let secondary: *mut AnyObject = msg_send![class!(NSColor), secondaryLabelColor];
    let _: () = msg_send![hand, setContentTintColor: secondary];
    let _: () = msg_send![tile, addSubview: hand];
    let drag = label(
        guide::TILE_DRAG_LABEL,
        10.0,
        false,
        NSRect {
            origin: NSPoint {
                x: width - 60.0,
                y: height / 2.0 - 18.0,
            },
            size: NSSize {
                width: 48.0,
                height: 14.0,
            },
        },
    );
    set_secondary(drag);
    center_text(drag);
    let _: () = msg_send![tile, addSubview: drag];

    // Tooltip, and the role VoiceOver reads.
    let _: () = msg_send![tile, setToolTip: ns_string(&guide::for_app(guide::TILE_TOOLTIP, app))];
    tile
}

unsafe fn app_icon(bundle: Option<&std::path::Path>) -> *mut AnyObject {
    let Some(path) = bundle.and_then(|p| p.to_str()) else {
        return std::ptr::null_mut();
    };
    let workspace: *mut AnyObject = msg_send![class!(NSWorkspace), sharedWorkspace];
    let icon: *mut AnyObject = msg_send![workspace, iconForFile: ns_string(path)];
    if !icon.is_null() {
        let _: () = msg_send![icon, setSize: NSSize { width: ICON, height: ICON }];
    }
    icon
}

/// `CuaDriverDragTile`: an NSView that starts a file drag of the app
/// bundle on mouse down. It takes every click inside it (including on its
/// icon and labels) and accepts the first click even while System Settings
/// is the active app.
fn tile_class() -> &'static objc2::runtime::AnyClass {
    use objc2::declare::ClassBuilder;
    use std::sync::OnceLock;

    static CLASS: OnceLock<&'static objc2::runtime::AnyClass> = OnceLock::new();
    CLASS.get_or_init(|| {
        let mut builder = ClassBuilder::new("CuaDriverDragTile", class!(NSView))
            .expect("CuaDriverDragTile already registered");
        if let Some(protocol) = objc2::runtime::AnyProtocol::get("NSDraggingSource") {
            builder.add_protocol(protocol);
        }
        unsafe {
            builder.add_method(
                objc2::sel!(mouseDown:),
                tile_mouse_down as extern "C" fn(_, _, _),
            );
            builder.add_method(
                objc2::sel!(hitTest:),
                tile_hit_test as extern "C" fn(_, _, _) -> _,
            );
            builder.add_method(
                objc2::sel!(acceptsFirstMouse:),
                tile_accepts_first_mouse as extern "C" fn(_, _, _) -> _,
            );
            builder.add_method(
                objc2::sel!(mouseDownCanMoveWindow),
                tile_cannot_move_window as extern "C" fn(_, _) -> _,
            );
            builder.add_method(
                objc2::sel!(draggingSession:sourceOperationMaskForDraggingContext:),
                tile_drag_operations as extern "C" fn(_, _, _, _) -> _,
            );
        }
        builder.register()
    })
}

extern "C" fn tile_hit_test(this: *mut AnyObject, _cmd: Sel, point: NSPoint) -> *mut AnyObject {
    // `point` is in the superview's coordinates, like `frame`.
    let frame: NSRect = unsafe { msg_send![this, frame] };
    let inside = point.x >= frame.origin.x
        && point.x < frame.origin.x + frame.size.width
        && point.y >= frame.origin.y
        && point.y < frame.origin.y + frame.size.height;
    if inside {
        this
    } else {
        std::ptr::null_mut()
    }
}

extern "C" fn tile_accepts_first_mouse(
    _this: *mut AnyObject,
    _cmd: Sel,
    _event: *mut AnyObject,
) -> Bool {
    Bool::YES
}

extern "C" fn tile_cannot_move_window(_this: *mut AnyObject, _cmd: Sel) -> Bool {
    Bool::NO
}

extern "C" fn tile_drag_operations(
    _this: *mut AnyObject,
    _cmd: Sel,
    _session: *mut AnyObject,
    _context: isize,
) -> usize {
    // NSDragOperationCopy | Link | Generic.
    1 | 2 | 4
}

extern "C" fn tile_mouse_down(this: *mut AnyObject, _cmd: Sel, event: *mut AnyObject) {
    let Some(bundle) = TILE_BUNDLE.with(|cell| cell.borrow().clone()) else {
        return;
    };
    let Some(path) = bundle.to_str() else {
        return;
    };
    unsafe {
        let url: *mut AnyObject = msg_send![class!(NSURL), fileURLWithPath: ns_string(path)];
        if url.is_null() {
            return;
        }
        let item: *mut AnyObject = msg_send![class!(NSDraggingItem), alloc];
        let item: *mut AnyObject = msg_send![item, initWithPasteboardWriter: url];
        if item.is_null() {
            return;
        }
        let bounds: NSRect = msg_send![this, bounds];
        let drag_frame = NSRect {
            origin: NSPoint {
                x: 12.0,
                y: (bounds.size.height - ICON) / 2.0,
            },
            size: NSSize {
                width: ICON,
                height: ICON,
            },
        };
        let icon = app_icon(Some(&bundle));
        let _: () = msg_send![item, setDraggingFrame: drag_frame contents: icon];
        let items: *mut AnyObject = msg_send![class!(NSArray), arrayWithObject: item];
        let _: *mut AnyObject = msg_send![this,
            beginDraggingSessionWithItems: items
            event: event
            source: this
        ];
    }
}

// ── Small AppKit helpers ─────────────────────────────────────────────────

/// A `CGColorRef`, typed so the Objective-C runtime check sees
/// `^{CGColor=}` rather than `void *`.
#[repr(transparent)]
#[derive(Clone, Copy)]
struct CGColorRef(*mut c_void);

unsafe impl objc2::Encode for CGColorRef {
    const ENCODING: objc2::Encoding =
        objc2::Encoding::Pointer(&objc2::Encoding::Struct("CGColor", &[]));
}

/// `&str` → autoreleased `NSString`.
unsafe fn ns_string(text: &str) -> *mut AnyObject {
    let owned = std::ffi::CString::new(text).unwrap_or_default();
    msg_send![class!(NSString), stringWithUTF8String: owned.as_ptr()]
}

unsafe fn symbol(name: &str) -> *mut AnyObject {
    msg_send![class!(NSImage),
        imageWithSystemSymbolName: ns_string(name)
        accessibilityDescription: std::ptr::null::<AnyObject>()
    ]
}

unsafe fn new_view(frame: NSRect) -> *mut AnyObject {
    let view: *mut AnyObject = msg_send![class!(NSView), alloc];
    msg_send![view, initWithFrame: frame]
}

unsafe fn label(text: &str, size: f64, bold: bool, frame: NSRect) -> *mut AnyObject {
    let label: *mut AnyObject = msg_send![class!(NSTextField), alloc];
    let label: *mut AnyObject = msg_send![label, initWithFrame: frame];
    let _: () = msg_send![label, setStringValue: ns_string(text)];
    let _: () = msg_send![label, setEditable: false];
    let _: () = msg_send![label, setBordered: false];
    let _: () = msg_send![label, setDrawsBackground: false];
    let _: () = msg_send![label, setSelectable: false];
    let _: () = msg_send![label, setUsesSingleLineMode: false];
    let cell: *mut AnyObject = msg_send![label, cell];
    if !cell.is_null() {
        // NSLineBreakByWordWrapping = 0.
        let _: () = msg_send![cell, setLineBreakMode: 0u64];
        let _: () = msg_send![cell, setWraps: true];
    }
    let font: *mut AnyObject = if bold {
        msg_send![class!(NSFont), boldSystemFontOfSize: size]
    } else {
        msg_send![class!(NSFont), systemFontOfSize: size]
    };
    let _: () = msg_send![label, setFont: font];
    label
}

/// The height `view` needs at its current width: a label's wrapped text,
/// else its frame.
unsafe fn needed_height(view: *mut AnyObject) -> f64 {
    let frame: NSRect = msg_send![view, frame];
    let has_cell: bool = msg_send![view, respondsToSelector: objc2::sel!(cell)];
    if !has_cell {
        return frame.size.height;
    }
    let cell: *mut AnyObject = msg_send![view, cell];
    if cell.is_null() {
        return frame.size.height;
    }
    let bounds = NSRect {
        origin: NSPoint { x: 0.0, y: 0.0 },
        size: NSSize {
            width: frame.size.width,
            height: 10_000.0,
        },
    };
    let size: NSSize = msg_send![cell, cellSizeForBounds: bounds];
    size.height.ceil()
}

unsafe fn set_secondary(label: *mut AnyObject) {
    let color: *mut AnyObject = msg_send![class!(NSColor), secondaryLabelColor];
    let _: () = msg_send![label, setTextColor: color];
}

unsafe fn center_text(label: *mut AnyObject) {
    // NSTextAlignmentCenter = 1.
    let _: () = msg_send![label, setAlignment: 1i64];
}

unsafe fn button(
    title: &str,
    frame: NSRect,
    action: Sel,
    target: *mut AnyObject,
) -> *mut AnyObject {
    let button: *mut AnyObject = msg_send![class!(NSButton), alloc];
    let button: *mut AnyObject = msg_send![button, initWithFrame: frame];
    let _: () = msg_send![button, setTitle: ns_string(title)];
    let _: () = msg_send![button, setBezelStyle: 1u64]; // rounded push button
    let _: () = msg_send![button, setTarget: target];
    let _: () = msg_send![button, setAction: action];
    button
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, OnceLock};

    static PANEL_ENV_MUTEX: OnceLock<Mutex<()>> = OnceLock::new();

    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        PANEL_ENV_MUTEX
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn env_off_recognises_documented_sentinels() {
        let _guard = env_lock();
        for v in &["0", "false", "FALSE", "no", "NO", "off", "Off"] {
            std::env::set_var("CUA_DRIVER_RS_PERMISSIONS_PANEL", v);
            assert!(
                env_off("CUA_DRIVER_RS_PERMISSIONS_PANEL"),
                "value {v:?} must turn the guide window off",
            );
        }
        std::env::remove_var("CUA_DRIVER_RS_PERMISSIONS_PANEL");
    }

    #[test]
    fn guide_window_is_on_unless_turned_off() {
        let _guard = env_lock();
        std::env::remove_var("CUA_DRIVER_RS_PERMISSIONS_PANEL");
        assert!(!env_off("CUA_DRIVER_RS_PERMISSIONS_PANEL"));
        for v in &["1", "true", "yes", "on", "garbage", ""] {
            std::env::set_var("CUA_DRIVER_RS_PERMISSIONS_PANEL", v);
            assert!(
                !env_off("CUA_DRIVER_RS_PERMISSIONS_PANEL"),
                "value {v:?} must keep the guide window on",
            );
        }
        std::env::remove_var("CUA_DRIVER_RS_PERMISSIONS_PANEL");
    }

    #[test]
    fn the_guide_leaves_a_centred_settings_list_and_its_switches_uncovered() {
        let settings_width = 723.0;
        let settings_sidebar = 243.0;
        for (width, height) in [(1280.0, 775.0), (1440.0, 875.0), (1920.0, 1055.0)] {
            let visible = NSRect {
                origin: NSPoint { x: 0.0, y: 0.0 },
                size: NSSize { width, height },
            };
            let at = guide_origin(visible, WIN_H);
            let list_left = (width - settings_width) / 2.0 + settings_sidebar;
            assert!(
                at.x + WIN_W <= list_left,
                "{width}: guide ends at {}",
                at.x + WIN_W
            );
            assert!(at.x >= 0.0 && at.y >= 0.0 && at.y + WIN_H <= height);
        }
    }

    #[test]
    fn the_host_is_the_app_that_encloses_the_executable() {
        let root = tempfile::tempdir().unwrap();
        let host = root.path().join("Host.app");
        std::fs::create_dir_all(host.join("Contents/Resources/vendor.app/bin")).unwrap();
        std::fs::write(host.join("Contents/Info.plist"), "").unwrap();
        for exe in [
            "Contents/MacOS/cua-driver",
            "Contents/Resources/cua-driver",
            "Contents/Resources/bin/cua-driver",
            "Contents/Resources/vendor.app/bin/cua-driver",
        ] {
            assert_eq!(enclosing_app(&host.join(exe)), Some(host.clone()), "{exe}");
        }
        assert_eq!(
            enclosing_app(std::path::Path::new("/usr/local/bin/cua-driver")),
            None
        );
        assert_eq!(host_app_name(), guide::APP_NAME);
    }

    #[test]
    fn the_shown_name_is_the_localized_one_settings_lists() {
        let root = tempfile::tempdir().unwrap();
        let bundle = root.path().join("Host.app");
        let contents = bundle.join("Contents");
        std::fs::create_dir_all(contents.join("Resources/en.lproj")).unwrap();
        std::fs::write(
            contents.join("Info.plist"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>com.example.host</string>
<key>CFBundleDevelopmentRegion</key><string>en</string>
<key>CFBundleName</key><string>HostRaw</string>
</dict></plist>"#,
        )
        .unwrap();
        assert_eq!(
            unsafe { bundle_shown_name(&bundle) }.as_deref(),
            Some("HostRaw")
        );
        let localized = root.path().join("Localized.app");
        std::fs::create_dir_all(localized.join("Contents/Resources/en.lproj")).unwrap();
        std::fs::copy(
            contents.join("Info.plist"),
            localized.join("Contents/Info.plist"),
        )
        .unwrap();
        std::fs::write(
            localized.join("Contents/Resources/en.lproj/InfoPlist.strings"),
            "\u{FEFF}\"CFBundleDisplayName\" = \"Host App\";\n",
        )
        .unwrap();
        assert_eq!(
            unsafe { bundle_shown_name(&localized) }.as_deref(),
            Some("Host App")
        );
        assert_eq!(
            unsafe { finder_name(&localized) }.as_deref(),
            Some("Localized")
        );
    }

    #[test]
    fn layout_fits_the_window() {
        let (rows, win_h) = stack([0.0; 9], true);
        let tops: Vec<f64> = rows.iter().map(|&(y, _)| y).collect();
        assert_eq!(
            tops,
            [20.0, 40.0, 72.0, 114.0, 142.0, 172.0, 228.0, 250.0, 320.0]
        );
        assert_eq!(win_h, WIN_H);
        for (y, h) in rows {
            let r = rect(PAD, y, CONTENT_W, h);
            assert!(r.origin.y >= 48.0, "row at {y} overlaps the bottom buttons");
            assert!(r.origin.y + r.size.height <= WIN_H);
        }
    }

    #[test]
    fn without_the_drag_tile_its_row_takes_no_room() {
        let (with, with_h) = stack([0.0; 9], true);
        let (without, without_h) = stack([0.0; 9], false);
        assert_eq!(without[TILE_ROW].1, 0.0);
        assert_eq!(without[8].0, with[8].0 - ROWS[TILE_ROW].0 - TILE_H);
        assert_eq!(without_h, with_h - ROWS[TILE_ROW].0 - TILE_H);
        assert_eq!(without[..TILE_ROW], with[..TILE_ROW]);
    }

    #[test]
    fn rows_grow_to_fit_a_long_host_name() {
        let (short, short_h) = stack([0.0; 9], true);
        let mut needed = [0.0; 9];
        needed[1] = 52.0;
        needed[3] = 35.2;
        let (long, long_h) = stack(needed, true);
        assert_eq!(long[1], (40.0, 52.0));
        assert_eq!(long[3], (140.0, 36.0));
        assert_eq!(long[8].0, short[8].0 + 26.0 + 18.0);
        assert_eq!(long_h, short_h + 26.0 + 18.0);
        let (last_y, last_h) = long[8];
        assert!(long_h - last_y - last_h >= BELOW_ROWS);
    }

    #[test]
    fn docked_rows_stack_inside_their_view() {
        for tile in [true, false] {
            // A wrapped add hint (the + route with a long path) and a long
            // host name in the title.
            let (rows, h) = dock_stack([36.0, 0.0, 48.0, 0.0], tile);
            for pair in rows.windows(2) {
                let (y, rh) = pair[0];
                assert!(y + rh <= pair[1].0, "docked row at {y} overlaps the next");
            }
            let (last_y, last_h) = rows[DOCK_TILE_ROW];
            assert!(last_y + last_h + DOCK_BELOW <= h);
            assert_eq!(rows[2].1, 48.0);
            assert_eq!(rows[DOCK_TILE_ROW].1 == 0.0, !tile);
        }
    }
}
