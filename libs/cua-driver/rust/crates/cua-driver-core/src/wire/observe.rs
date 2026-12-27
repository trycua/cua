// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What a `get_window_state` answer says beside its rows and its image: why a
//! tree or an image is missing, what else is open, and how long it all took.

mod desktop;
mod window;
pub(crate) use desktop::{desktop_failed, desktop_image};
pub(crate) use window::{closing, silent_tree, ResponseParts};

use super::{append_overlay_note, frame};
use crate::{
    accessibility::Node,
    action_record::EscalationKind,
    background_input::{refusal_codes, SCREEN_LOCKED_HINT},
    engine::observe::Walked,
    os_backend::{
        AttemptOutcome, AxScope, IntegrityBar, NativeFacts, OpenKind, OpenWindow, OsCapabilities,
        RawTree, Refusal, Renderer, ShotAttempt, ShotFault, TreeSource, WindowFacts, WindowFault,
        WindowId, WindowTarget,
    },
    screen_lock,
    walk_budget::{cold_start_timeout_reason, WalkOutcome, WalkStop},
    window_inspection::{mark_browser_chrome_capture_coverage, BrowserChromeCaptureCoverage},
    window_target::describe_candidates,
};
use cua_driver_contract::Platform;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

/// Why a window can't be read, and the call that finds one that can.
pub(crate) fn window_fault(target: (u32, Option<u64>), fault: &WindowFault) -> (String, Value) {
    let (pid, window) = target;
    let id = window.unwrap_or_default();
    let mut facts = json!({"pid": pid});
    if window.is_some() {
        facts["window_id"] = json!(window);
    }
    let (code, message) = match fault {
        WindowFault::NotFound { pid_alive } => {
            let next = if *pid_alive {
                format!("Call list_windows with pid={pid} for current window_ids.")
            } else {
                format!(
                    "No process was found for pid {pid}. Call list_windows without the old pid \
                     and select the app's current pid and window_id."
                )
            };
            facts["stale_pid_alive"] = json!(pid_alive);
            facts["suggestion"] = json!(next);
            (
                "window_id_not_found",
                format!(
                    "No window with window_id {id} exists for pid {pid}: it is stale or no longer \
                     running; refresh list_windows. {next}"
                ),
            )
        }
        WindowFault::OwnedBy { pid: owner, app } => {
            let owner = owner.0;
            facts["owner_pid"] = json!(owner);
            let mut named = String::new();
            // macOS runs the Open and Save panels of a sandboxed app in a
            // process of their own.
            let mut panel = "";
            if let Some(app) = app {
                facts["owner_app_name"] = json!(app);
                named = format!(" (\"{app}\")");
                panel = " An app's Open/Save panel can belong to a panel service instead.";
            }
            let next = format!(
                "Re-call get_window_state with pid={owner} and the same window_id, or call \
                 list_windows with pid={pid} for this pid's own windows."
            );
            facts["suggestion"] = json!(next);
            (
                "window_owner_pid_mismatch",
                format!(
                    "window_id {id} belongs to pid {owner}{named}, not pid {pid}.{panel} {next}"
                ),
            )
        }
        WindowFault::Unattributed(why) => ("window_owner_pid_mismatch", why.clone()),
        WindowFault::Ambiguous(windows) => {
            facts["effect"] = json!("refused");
            facts["candidates"] = json!(windows);
            (
                "ambiguous_window_target",
                format!(
                    "pid {pid} owns more than one window and none is known to be in use: {}. \
                     Provide window_id.",
                    describe_candidates(windows)
                ),
            )
        }
        WindowFault::NoWindow(note) => {
            let note = note.as_ref().map(|n| format!(" {n}")).unwrap_or_default();
            (
                "window_id_not_found",
                format!("No windows found for pid {pid}. Provide window_id.{note}"),
            )
        }
        WindowFault::Unanswered(waited) => {
            facts["waited_ms"] = json!(waited.as_millis() as u64);
            (
                "windowserver_busy",
                format!(
                    "The window system did not say within {} ms whose window_id {id} is, so \
                     nothing was read. Retry in a moment.",
                    waited.as_millis()
                ),
            )
        }
    };
    facts["code"] = json!(code);
    (message, facts)
}

/// What a tree says less than the window shows, worst cause first.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Shortfall {
    /// macOS reports no windows of any app while its screen is locked.
    ScreenLocked,
    Unresponsive,
    Launching,
    Unresolved {
        windows: usize,
        error: Option<(i32, &'static str)>,
        /// The window whose tree holds this one, an app's own popup (#7672).
        host: Option<WindowId>,
    },
    Barred(IntegrityBar),
    /// The accessibility source says so itself.
    Reported(String),
    /// The rows are of the whole application.
    Unscoped,
    Msaa,
    ColdTimeout,
    /// The walk was cut short before it found anything to act on.
    Stopped,
    Occluded,
    Empty {
        pixels_need_focus: bool,
    },
}

impl Shortfall {
    pub fn of<S>(
        tree: &RawTree<S>,
        bound: bool,
        cold: bool,
        capabilities: OsCapabilities,
    ) -> Option<Self> {
        let stop = tree.walk.stop;
        let empty = !tree.nodes.rows().any(|row| row.index.is_some());
        let nothing = Self::Empty {
            pixels_need_focus: capabilities.pixels_need_focus,
        };
        match &tree.source {
            TreeSource::Ax { scope, .. } => match (stop, scope) {
                (Some(WalkStop::AppUnresponsive), _) => Some(Self::Unresponsive),
                (Some(WalkStop::AppLookupTimeout), AxScope::Unresolved { .. }) => {
                    Some(Self::Launching)
                }
                (_, &AxScope::Unresolved { windows, error, .. }) => Some(Self::Unresolved {
                    windows,
                    error,
                    host: None,
                }),
                (_, AxScope::Matched) => empty.then_some(nothing),
            },
            TreeSource::Uia {
                barred: Some(bar), ..
            } => Some(Self::Barred(bar.clone())),
            TreeSource::Uia { msaa: true, .. } => Some(Self::Msaa),
            TreeSource::Uia { .. } if empty && stop.is_some() => Some(Self::Stopped),
            TreeSource::Uia { occluded: true, .. } => Some(Self::Occluded),
            TreeSource::Uia { .. } => empty.then_some(nothing),
            TreeSource::Atspi(source) => {
                let unread = tree.nodes.rows().next().is_none() && !source.trusted;
                match &source.degraded {
                    Some(why) if source.withheld || unread => Some(Self::Reported(why.clone())),
                    _ if stop.is_some() && unread => Some(Self::Stopped),
                    _ if !bound => Some(Self::Unscoped),
                    why if !source.trusted => {
                        Some(Self::Reported(why.clone().unwrap_or_else(|| {
                            "x11_property_fallback_partial: AT-SPI was unavailable and Cua Driver \
                             only recovered window metadata. Treat it as discovery evidence; it \
                             cannot prove checked state."
                                .to_owned()
                        })))
                    }
                    _ if cold && stop == Some(WalkStop::Timeout) => Some(Self::ColdTimeout),
                    _ if empty && stop.is_some() => Some(Self::Stopped),
                    _ => empty.then_some(nothing),
                }
            }
        }
    }

    fn reason(&self, window: WindowTarget, source: &TreeSource, walk: &WalkOutcome) -> String {
        let (pid, id) = window.key();
        match self {
            Self::ScreenLocked => format!(
                "screen_locked: window_id {id} has no accessibility tree because \
                 {SCREEN_LOCKED_HINT}."
            ),
            Self::Unresponsive => format!(
                "app_unresponsive: pid {pid} is not answering accessibility requests. Its main \
                 thread is busy or blocked, so no read or input can reach it until it recovers. \
                 Wait and retry; if it stays frozen, the app itself needs attention (for example, \
                 quit and reopen it)"
            ),
            Self::Launching => format!(
                "ax_app_launching: window_id {id} exists and is owned by pid {pid}, but that app \
                 has not finished launching and did not answer accessibility within the {} ms \
                 timeout_ms budget. The tree is returned EMPTY because the window's accessibility \
                 surface is not available yet.",
                walk.timeout_ms
            ),
            Self::Unresolved {
                windows,
                error,
                host,
            } => {
                let evidence = match error {
                    Some((code, name)) => {
                        format!("reading that pid's AXWindows failed with AXError {code} ({name})")
                    }
                    None => format!(
                        "none of the {windows} AXWindow element(s) under that pid reports this \
                         CGWindowID"
                    ),
                };
                let popup = host.map(|WindowId(host)| {
                    format!(
                        " This window is a popup of the app whose elements are in the tree of \
                         window_id {host} (ax_host_window_id): call get_window_state with \
                         window_id {host} and act on the popup's items by element_token."
                    )
                });
                format!(
                    "ax_window_unresolved: window_id {id} exists and is owned by pid {pid}, but \
                     {evidence}. The tree is returned EMPTY on purpose: the accessibility \
                     elements reachable under this pid belong to other surfaces (the menu bar, \
                     other windows), not to the requested window, so presenting them would \
                     misground the next action.{}",
                    popup.unwrap_or_default()
                )
            }
            Self::Barred(IntegrityBar::Higher(why) | IntegrityBar::Unknown(why))
            | Self::Reported(why) => why.clone(),
            Self::Unscoped => "accessibility_window_identity_unproven: tree is \
                               application-scoped; exact-window element tokens and bounds are \
                               unavailable"
                .to_owned(),
            Self::Msaa => "msaa_fallback_partial: the UIA provider was unavailable and Cua Driver \
                           used a partial MSAA tree. Treat it as discovery evidence only; it \
                           cannot prove checked state."
                .to_owned(),
            Self::ColdTimeout => cold_start_timeout_reason("atspi", walk.timeout_ms),
            Self::Stopped => walk.note().unwrap_or_default(),
            Self::Occluded => "chromium_occluded_possibly_stale: this Chromium/Electron window is \
                               occluded (covered, minimized, hidden, or off-monitor), so Chromium \
                               may serve a stale UIA tree. Uncover the window before \
                               re-snapshotting for fresh values or sending UIA writes."
                .to_owned(),
            Self::Empty { .. } => {
                if matches!(source, TreeSource::Atspi(_)) {
                    return "atspi_tree_empty: the AT-SPI walk returned no actionable elements. \
                            Common causes: the a11y bridge is off (enable `gsettings set \
                            org.gnome.desktop.interface toolkit-accessibility true`), the daemon \
                            is not on the desktop session bus (DBUS_SESSION_BUS_ADDRESS \
                            unreachable — run `cua-driver doctor`), or the window is a non-AX \
                            surface (canvas/WebGL/custom-drawn). Do not treat element data as \
                            authoritative — verify via the screenshot, and re-snapshot after \
                            enabling a11y or if the app just launched."
                        .to_owned();
                }
                let api = match source {
                    TreeSource::Uia { .. } => "UIA",
                    _ => "AX",
                };
                format!(
                    "ax_tree_empty: the {api} walk returned no actionable elements. The window \
                     may be a non-{api} surface (canvas/WebGL/custom-drawn) or its accessibility \
                     tree was not ready (Chromium/Electron require an {api}-enable + settle). Do \
                     not treat element data as authoritative — re-snapshot if the app just \
                     launched, otherwise switch to the visual path."
                )
            }
        }
    }

    /// The next rung to try, and why it can work.
    fn escalation(&self, pictured: bool) -> Option<(&'static str, String)> {
        let screenshot = if pictured {
            "the screenshot in this response"
        } else {
            "a new screenshot (this response has none)"
        };
        Some(match self {
            Self::ScreenLocked => (
                "wait_for_unlock",
                "observation-only while the screen is locked: no delivery mode can reach the app, \
                 and foreground input would go to the lock screen. Re-snapshot after the Mac is \
                 woken and unlocked."
                    .to_owned(),
            ),
            Self::Unresponsive => (
                "wait",
                "the app's main thread is not answering, so no delivery mode can reach it: \
                 background and foreground input both fail until it recovers. Re-snapshot in a \
                 moment; the screenshot in this response is still the requested window."
                    .to_owned(),
            ),
            Self::Launching => (
                "foreground",
                "observation-only until the app finishes launching: re-snapshot in a moment or \
                 with a larger timeout_ms. Background input (including px) is refused while the \
                 window's AX surface is unresolved; act with delivery_mode:\"foreground\" only if \
                 you cannot wait."
                    .to_owned(),
            ),
            Self::Unresolved { host, .. } => {
                let next = match host {
                    Some(WindowId(host)) => format!(
                        "Its elements are in window_id {host}'s tree: snapshot that window and \
                         act by element_token, or act with delivery_mode:\"foreground\"."
                    ),
                    None => "Re-snapshot after the app settles, or act with \
                             delivery_mode:\"foreground\"."
                        .to_owned(),
                };
                (
                    "foreground",
                    format!(
                        "observation-only: the screenshot in this response IS the requested \
                         window, but background input (including px) is refused while its AX \
                         surface is unresolved — events could reach a same-process sibling \
                         window. {next}"
                    ),
                )
            }
            Self::Barred(IntegrityBar::Higher(_)) => (
                "elevate",
                format!(
                    "observation-only: UIPI blocks UI Automation and input (including pixel \
                     clicks, PostMessage, and SendInput) against this window at Cua Driver's \
                     current integrity level. Observe {screenshot}, run Cua Driver elevated to \
                     interact with it, or interact with a non-elevated instance of the app."
                ),
            ),
            Self::Barred(IntegrityBar::Unknown(_)) => (
                "px",
                format!(
                    "the target's integrity level is unknown, so its UI Automation tree was not \
                     read. Act by pixel (x,y) off {screenshot} and check the effect afterwards."
                ),
            ),
            Self::Empty { pixels_need_focus } => {
                let (kind, reason) = non_ax_escalation(*pixels_need_focus);
                let next = match kind {
                    EscalationKind::RetryWithPixelTarget => "px",
                    _ => "foreground",
                };
                (next, reason.to_owned())
            }
            _ => return None,
        })
    }
}

/// The next rung for a surface that has no accessibility tree. An element
/// index has nothing to bind to there, so the deliberate move is a pixel
/// action, which some sessions deliver only to the window that has the focus.
pub fn non_ax_escalation(pixels_need_focus: bool) -> (EscalationKind, &'static str) {
    if pixels_need_focus {
        (
            EscalationKind::RetryWithForegroundDelivery,
            "non-AX surface on Wayland: a specific unfocused window can't be pixel-targeted in \
             the background (libei injects to the compositor's focus). bring_to_front, then click \
             by pixel off the screenshot with delivery_mode:\"foreground\".",
        )
    } else {
        (
            EscalationKind::RetryWithPixelTarget,
            "non-AX surface — act by pixel (x,y) off the screenshot in this response (an element \
             px action).",
        )
    }
}

/// Publish how a walk went.
pub(crate) fn walk<S>(
    window: WindowTarget,
    walked: &Walked<S>,
    pictured: bool,
    facts: Option<&WindowFacts>,
    out: &mut Value,
) {
    let tree = &walked.tree;
    tree.walk.apply(out);
    match &tree.source {
        TreeSource::Ax {
            scope: AxScope::Unresolved {
                seen: Some(seen), ..
            },
            ..
        } => out["ax_enumeration"] = json!(seen),
        TreeSource::Atspi(source) => {
            out["bounds_complete"] = json!(source.bounds_complete);
            if let Some(why) = &source.frames_suppressed {
                out["frame_suppressed"] = json!(true);
                out["frame_suppressed_reason"] = json!(why);
            }
        }
        _ => {}
    }
    if let Some(facts) = facts {
        let coverage = match (facts.renderer, &facts.native) {
            (Renderer::Chromium, NativeFacts::Macos { .. }) => {
                Some(BrowserChromeCaptureCoverage::MayBeIncomplete)
            }
            (Renderer::Chromium, NativeFacts::Windows { .. }) => {
                Some(BrowserChromeCaptureCoverage::NotObservable)
            }
            _ => None,
        };
        mark_browser_chrome_capture_coverage(out, coverage);
    }
    let Some(shortfall) = &walked.shortfall else {
        return;
    };
    out["degraded"] = json!(true);
    out["degraded_reason"] = json!(shortfall.reason(window, &tree.source, &tree.walk));
    if let Some((next, reason)) = shortfall.escalation(pictured) {
        out["escalation"] = json!({"recommended": next, "reason": reason});
    }
    if let Shortfall::Unresolved {
        host: Some(host), ..
    } = shortfall
    {
        out["ax_host_window_id"] = json!(host.0);
    }
}

/// The text between `elements=N` and the tree: the rest of that line,
/// warnings, and a blank line.
pub(crate) fn preamble(
    walk: &WalkOutcome,
    source: &TreeSource,
    shortfall: Option<&Shortfall>,
) -> String {
    let mut text = String::new();
    let mut line = |line: &str| {
        text.push_str(line);
        text.push('\n');
    };
    match source {
        // The macOS tree starts with its own note.
        TreeSource::Ax { .. } => line(""),
        TreeSource::Uia { occluded, .. } => {
            line("");
            if let Some(note) = walk.note() {
                line(&note);
            }
            if *occluded {
                line(
                    "Note: this Chromium window is occluded, so its UIA tree may be stale; \
                     uncover it before re-snapshotting for fresh values or sending UIA writes.",
                );
            }
        }
        TreeSource::Atspi(source) => {
            line(&format!(" walk_ms={}", walk.elapsed_ms));
            if let (true, Some(why)) = (source.withheld, &source.degraded) {
                line(&format!("⚠️ {why}"));
            } else if let Some(note) = walk.note() {
                line(&note);
            } else if let Some(why) = &source.frames_suppressed {
                line(&format!("⚠️ element frames omitted: {why}"));
            } else if !source.bounds_complete {
                line(
                    "⚠️ bounds phase ran out of time: some elements have no frame (element_token \
                     clicks still work; pixel targeting may not). Retry with a larger timeout_ms \
                     if you need frames.",
                );
            }
            if shortfall == Some(&Shortfall::ColdTimeout) {
                let why = cold_start_timeout_reason("atspi", walk.timeout_ms);
                line(&format!("⚠️ {why}"));
            }
        }
    }
    text.push('\n');
    text
}

/// The tree text of a walk that never returned.
fn no_tree(platform: Platform, window: u64) -> String {
    let api = match platform {
        Platform::Windows => "UIA provider",
        Platform::Macos => "accessibility server",
        Platform::Linux => "AT-SPI provider",
    };
    // A read can have neither an actionable screenshot nor a foreground
    // grant, so how to deliver input is left to the caller.
    format!(
        "(The {api} of window_id {window} did not answer. Refresh the window state for controls.)"
    )
}

pub(crate) fn unanswered_walk(pid: u32, timeout_ms: u64, waited: Duration) -> String {
    format!(
        "The accessibility walk of pid {pid} did not return within {} s: one call stopped \
         answering past the {timeout_ms} ms timeout_ms budget. Retry, or act by pixel (x,y) off a \
         screenshot-only get_window_state (include_accessibility_tree:false).",
        waited.as_secs()
    )
}

/// A browser that has not built its page tree yet shows only its own controls
/// (#7698).
pub(crate) fn page_pending(platform: Platform) -> &'static str {
    match platform {
        Platform::Macos => {
            "This app has not exposed its page content to accessibility yet, so the tree holds \
             browser chrome only (toolbar, address bar, menus). The driver asked it to build the \
             page tree and checks again on every read; a freshly launched browser can take over a \
             minute. To get page content at once, relaunch the app with \
             --force-renderer-accessibility."
        }
        _ => {
            "This Chromium or Electron window has not finished publishing its web content to \
             AT-SPI yet, so the tree may hold browser chrome only. The driver requested its \
             accessibility tree and will retry settling on the next read; retry in a moment or \
             with a larger timeout_ms."
        }
    }
}

/// A row as `[N] Role "label"`.
pub(crate) fn focused_row(row: &Node<'_>) -> String {
    let label = row.title.or(row.description).or(row.automation_id);
    let label = label.map(|l| format!(" \"{l}\"")).unwrap_or_default();
    format!("[{}] {}{label}", row.index.unwrap_or_default(), row.role)
}

/// Pixels of a window on another Space can be old. AppKit keeps drawing there;
/// an app with its own renderer may not.
fn off_space(renderer: Renderer) -> Option<&'static str> {
    match renderer {
        Renderer::System => None,
        Renderer::Chromium => Some(
            "This browser window is on another Space. Chromium pauses painting and accessibility \
             updates while its window is not visible, so this screenshot and tree can show an \
             older state. Actions are still delivered: confirm their effect after the window is \
             shown, not from this read.",
        ),
        Renderer::Own => Some(
            "This window is on another Space and its app bundles a renderer that can pause \
             painting while hidden, so this screenshot may show an older state; the accessibility \
             tree is the better signal but can lag too, so confirm an action's effect in a later \
             read or after the window is shown.",
        ),
    }
}

/// Publish what the window system says of a window, and add the sentences for
/// the end of the answer to `notes`.
pub(crate) fn window_facts(
    pid: u32,
    facts: &WindowFacts,
    out: &mut Value,
    notes: &mut Vec<String>,
) {
    for (field, name) in [("app_name", &facts.app), ("window_title", &facts.title)] {
        if !name.is_empty() {
            out[field] = json!(name);
        }
    }
    match &facts.native {
        NativeFacts::Macos { on_current_space } => {
            if *on_current_space == Some(false) {
                out["on_current_space"] = json!(false);
                if let Some(note) = off_space(facts.renderer) {
                    out["off_space_staleness"] = json!(note);
                    notes.push(note.to_owned());
                }
            }
        }
        NativeFacts::Windows { owned, enabled } => {
            if !owned.is_empty() {
                let record =
                    |(id, title): &(WindowId, String)| json!({"window_id": id.0, "title": title});
                out["window_enabled"] = json!(enabled);
                out["owned_windows"] = owned.iter().map(record).collect();
            }
        }
        NativeFacts::Linux { popup, over } => {
            if *popup {
                out["popup"] = json!(true);
            }
            for window in over {
                let (list, record) = open_window(pid, window);
                match &mut out[list] {
                    Value::Array(records) => records.push(record),
                    records => *records = json!([record]),
                }
            }
            let follow_up: Vec<_> = over.iter().map(|open| follow_up(pid, open)).collect();
            if !follow_up.is_empty() {
                let note = follow_up.join(" ");
                out["follow_up"] = json!(note);
                notes.push(note);
            }
        }
    }
}

fn open_window(pid: u32, open: &OpenWindow) -> (&'static str, Value) {
    let mut record = json!({
        "window_id": open.id.0,
        "title": open.title,
        "bounds": frame(&open.frame),
    });
    match open.kind {
        OpenKind::Dialog { of, modal } => {
            record["transient_for"] = json!(of.0);
            record["modal"] = json!(modal);
            if open.pid != Some(pid) {
                record["owning_pid"] = json!(open.pid);
            }
            ("dialogs", record)
        }
        OpenKind::Popup => {
            record["pid"] = json!(open.pid);
            ("popups", record)
        }
    }
}

/// The call that acts on a window that is open over another.
fn follow_up(pid: u32, open: &OpenWindow) -> String {
    let id = open.id.0;
    match open.kind {
        OpenKind::Dialog { of, modal } => {
            let owner = open.pid.filter(|owner| *owner != pid);
            format!(
                "dialog \"{}\" (window_id {id}, transient of window {}{}{}) is open over this \
                 window: call get_window_state(pid={pid}, window_id={id}) to index it and act \
                 there (pid-only keys go to it).",
                open.title,
                of.0,
                if modal { ", modal" } else { "" },
                owner
                    .map(|owner| format!(
                        ", owned by a different process pid {owner}, not pid {pid}"
                    ))
                    .unwrap_or_default(),
            )
        }
        OpenKind::Popup => {
            let [x, y, w, h] = super::whole(&open.frame);
            format!(
                "popup (window_id {id}, bounds x={x} y={y} {w}x{h}) is open: call \
                 get_window_state(pid={pid}, window_id={id}) to index its items and click them by \
                 element_token."
            )
        }
    }
}

/// Why a requested image is missing from a read that still returns a tree.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct FrameFailure {
    /// What a later pixel action is told.
    pub code: &'static str,
    pub timed_out: bool,
    /// Published as `screenshot_error`.
    pub error: Value,
    /// A text part for callers that read no structured content.
    pub note: Option<String>,
}

fn shot_reason(window: u64, fault: &ShotFault) -> String {
    match fault {
        ShotFault::Gone => format!("window {window} closed before it was captured"),
        ShotFault::Mismatch(wrong) => format!(
            "the image is {}x{} and the window {:.0}x{:.0}",
            wrong.image.0, wrong.image.1, wrong.window.0, wrong.window.1
        ),
        ShotFault::TimedOut(limit) => format!(
            "window {window} capture timed out after {} ms",
            limit.as_millis()
        ),
        ShotFault::Minimized(why)
        | ShotFault::Unidentified(why)
        | ShotFault::Locked(why)
        | ShotFault::Failed(why) => why.clone(),
    }
}

/// The evidence of a missing image, shared with the refusal of an action on
/// its pixels.
pub(crate) fn shot_evidence(window: u64, fault: &ShotFault) -> Value {
    let (code, suggestion) = match fault {
        ShotFault::Gone => (
            "px_window_not_found",
            "refusing to interpret window-local pixels as screen-absolute; call list_windows for \
             a current window_id",
        ),
        ShotFault::Mismatch(wrong) => {
            return json!({
                "code": "px_frame_mismatch",
                "window_id": window,
                "window_bounds": {"width": wrong.window.0, "height": wrong.window.1},
                "capture_size": {"width": wrong.image.0, "height": wrong.image.1},
                "scale_x": wrong.scale.0,
                "scale_y": wrong.scale.1,
                "suggestion": "re-list and re-snapshot the exact window; do not reuse coordinates \
                               from a different surface",
            })
        }
        ShotFault::Locked(_) => (
            refusal_codes::SCREEN_LOCKED,
            screen_lock::CAPTURE_SCREEN_LOCKED_SUGGESTION,
        ),
        ShotFault::Minimized(_) => (
            "window_minimized",
            "Read the accessibility tree with include_screenshot:false or restore the window \
             before taking a screenshot.",
        ),
        ShotFault::Unidentified(_) => (
            "surface_identity_unproven",
            "capture the full output explicitly, or retry on a compositor backend that supports \
             identified per-window capture",
        ),
        ShotFault::TimedOut(_) | ShotFault::Failed(_) => (
            "px_capture_unavailable",
            "re-snapshot the window after capture permission/state recovers",
        ),
    };
    json!({
        "code": code,
        "window_id": window,
        "reason": shot_reason(window, fault),
        "suggestion": suggestion,
    })
}

/// Why a window-local pixel can't be placed on the screen. Taking it as
/// screen-absolute would act on whatever is behind the window (#2237).
pub(crate) fn pixel_frame_fault(window: u64, fault: &ShotFault) -> (String, Value) {
    let message = match fault {
        ShotFault::Gone => format!(
            "window_id {window} has no live frame, so window-local pixels cannot be translated to \
             screen coordinates. Refusing to dispatch — treating them as screen-absolute would \
             act on whatever is behind the closed window. Call list_windows for a current \
             window_id, then re-snapshot with get_window_state."
        ),
        ShotFault::Mismatch(wrong) => format!(
            "window_id {window}'s capture is {}x{}, but its WindowServer bounds are {:.2}x{:.2} \
             points (scale_x={:.4}, scale_y={:.4}). These are not one coherent 1x/2x frame. \
             Refusing to dispatch. Read the window again with get_window_state, or act by \
             element_token.",
            wrong.image.0,
            wrong.image.1,
            wrong.window.0,
            wrong.window.1,
            wrong.scale.0,
            wrong.scale.1
        ),
        _ => format!(
            "window_id {window}'s current capture is unavailable ({}), so its pixel coordinate \
             frame cannot be verified. Refusing to dispatch. Act by element_token, and call \
             check_permissions if every capture fails.",
            shot_reason(window, fault)
        ),
    };
    (message, shot_evidence(window, fault))
}

/// What a read says of an image it could not take or deliver: the failure it
/// reports beside the tree, or the end of the call.
pub(crate) fn shot_failure(
    platform: Platform,
    window: WindowTarget,
    fault: &ShotFault,
) -> Result<FrameFailure, Refusal> {
    let id = window.window.0;
    let reason = shot_reason(id, fault);
    let timed_out = matches!(fault, ShotFault::TimedOut(_));
    let error = shot_evidence(id, fault);
    let code = match fault {
        ShotFault::Gone => "px_window_not_found",
        ShotFault::Mismatch(_) => "px_frame_mismatch",
        ShotFault::Locked(_) => refusal_codes::SCREEN_LOCKED,
        ShotFault::Minimized(_) => "window_minimized",
        ShotFault::Unidentified(_) => "surface_identity_unproven",
        ShotFault::TimedOut(_) | ShotFault::Failed(_) => "px_capture_unavailable",
    };
    let (error, note) = match (platform, fault) {
        (Platform::Linux, ShotFault::Gone) => {
            let fault = WindowFault::NotFound { pid_alive: true };
            let target = (window.pid.0, Some(id));
            return Err(Refusal::Window { target, fault });
        }
        (Platform::Linux, ShotFault::Failed(_) | ShotFault::TimedOut(_)) => {
            return Err(Refusal::failed(format!(
                "Capture error: window screenshot failed for window {id}: {reason}"
            )));
        }
        (Platform::Linux, _) => (error, None),
        (Platform::Windows, _) => {
            let note = format!("screenshot unavailable: {reason}");
            (json!(reason), Some(note))
        }
        (Platform::Macos, _) => {
            let note = format!(
                "Screenshot unavailable ({code}, capture_timed_out={timed_out}); accessibility \
                 tree is valid, pixel actions require a fresh screenshot."
            );
            (error, Some(note))
        }
    };
    Ok(FrameFailure {
        code,
        timed_out,
        error,
        note,
    })
}

/// The error of a read that has neither a tree nor an image. Windows reports
/// the failed capture as an ordinary response.
pub(crate) fn nothing_read(
    platform: Platform,
    window: u64,
    failure: Option<&FrameFailure>,
) -> Option<String> {
    match platform {
        Platform::Windows => None,
        Platform::Macos => {
            Some("No content produced (neither AX tree nor screenshot succeeded)".to_owned())
        }
        Platform::Linux => {
            let reason = failure
                .and_then(|f| f.error["reason"].as_str())
                .map_or_else(
                    || " and no screenshot was returned".to_owned(),
                    |error| format!(" and no screenshot could be captured ({error})"),
                );
            Some(format!(
                "No content produced for window_id {window}: the accessibility tree was skipped \
                 (include_accessibility_tree:false){reason}."
            ))
        }
    }
}

/// How long the parts of a read took.
pub(crate) struct Timings {
    pub started: Instant,
    pub preflight: Duration,
    pub revalidation: Duration,
    pub launch_wait: Duration,
    pub walk: Duration,
    pub capture: Duration,
}

/// Longer than this, a read is logged with where the time went.
const SLOW_READ: Duration = Duration::from_secs(3);

impl Timings {
    /// Publish them with what the capture tried, if there was one.
    pub fn publish(
        self,
        window: WindowTarget,
        encode: Duration,
        capture: Option<(Vec<ShotAttempt>, Option<&FrameFailure>)>,
        out: &mut Value,
    ) {
        let ms = |time: Duration| time.as_millis() as u64;
        let total = self.started.elapsed();
        let attempts = capture.as_ref().map_or(&[][..], |(tried, _)| tried);
        out["timings_ms"] = json!({
            "preflight": ms(self.preflight),
            "revalidation": ms(self.revalidation),
            "ax_launch_wait": ms(self.launch_wait),
            "ax_walk": ms(self.walk),
            "capture_total": ms(self.capture),
            "capture_attempts": attempts,
            "encode": ms(encode),
            "total": ms(total),
        });
        let failed = |attempt: &ShotAttempt| attempt.outcome != AttemptOutcome::Ok;
        if total > SLOW_READ || attempts.iter().any(failed) {
            let (pid, window_id) = window.key();
            tracing::warn!(
                pid,
                window_id,
                timings_ms = %out["timings_ms"],
                "get_window_state timing summary"
            );
        }
        if let Some((attempts, failure)) = &capture {
            out["capture_timed_out"] = json!(failure.is_some_and(|f| f.timed_out));
            if let (None, Some(last)) = (failure, attempts.last()) {
                out["capture_backend"] = json!(last.backend);
            }
        }
    }
}

#[cfg(test)]
mod tests;
