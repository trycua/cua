// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What a `get_window_state` answer says beside its rows and its image: why a
//! tree or an image is missing, what else is open, and how long it all took.

mod desktop;
mod image;
mod window;
pub(crate) use desktop::desktop_image;
#[cfg(test)]
pub(crate) use image::desktop_response;
pub(crate) use image::{desktop_output, window_output, WindowOutput};
pub(crate) use window::{closing, silent_tree, window_response, ResponseParts};

use super::{append_overlay_note, frame};
use crate::{
    accessibility::{Node, Quoted, Role},
    engine::observe::Walked,
    os::{
        AttemptOutcome, NativeFacts, OpenKind, OpenWindow, OsCapabilities, RawTree, Refusal,
        RefusalCode, Renderer, ShotAttempt, TreeScope, TreeSource, WindowFacts, WindowId,
        WindowTarget,
    },
    walk_budget::{cold_start_timeout_reason, WalkOutcome, WalkStop},
    window_inspection::{mark_browser_chrome_capture_coverage, BrowserChromeCaptureCoverage},
};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

/// Why a tree says less than its window shows, and what can still be done.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Shortfall {
    /// `code: the cause`.
    reason: String,
    /// The next rung to try, and why it can work.
    next: Option<(&'static str, &'static str)>,
    /// The window whose tree holds this one, an app's own popup (#7672).
    host: Option<WindowId>,
}

const UNRESOLVED: &str = "ax_window_unresolved";

/// Pixels of a surface that has no accessibility tree.
const BY_PIXEL: (&str, &str) = (
    "px",
    "it has nothing an element token could name: act by pixel (x,y) from a screenshot",
);

impl Shortfall {
    fn new(reason: impl Into<String>, next: Option<(&'static str, &'static str)>) -> Self {
        Self {
            reason: reason.into(),
            next,
            host: None,
        }
    }

    /// No app shows its windows to accessibility while the screen is locked.
    pub fn screen_locked() -> Self {
        let next = "nothing reaches the app until the user has unlocked the screen";
        Self::new(
            "screen_locked: apps publish no windows while the screen is locked",
            Some(("wait_for_unlock", next)),
        )
    }

    /// The window exists, and no accessibility window claims it.
    pub fn is_unresolved(&self) -> bool {
        self.reason.starts_with(UNRESOLVED)
    }

    /// Its rows are in the tree of `host`.
    pub fn held_by(&mut self, host: WindowId) {
        let id = host.0;
        self.reason.push_str(&format!(
            ". It is a popup whose items are in the tree of window_id {id}: read that window and \
             act by element_token"
        ));
        self.host = Some(host);
    }

    pub fn of<S>(
        tree: &RawTree<S>,
        bound: bool,
        cold: bool,
        capabilities: OsCapabilities,
    ) -> Option<Self> {
        let stop = tree.walk.stop;
        let empty = !tree.nodes.actionable;
        let stopped = || {
            let note = tree.walk.note().unwrap_or_default();
            Some(Self::new(note, None))
        };
        let nothing = |code| {
            let next = if capabilities.pixels_need_focus {
                (
                    "foreground",
                    "pixels reach only the focused window in this session: act by pixel with \
                     delivery_mode:\"foreground\"",
                )
            } else {
                BY_PIXEL
            };
            let reason = format!(
                "{code}: the walk found nothing to act on. The window may be drawn without \
                 accessibility, or still be starting: read it again, or use the screenshot"
            );
            empty.then(|| Self::new(reason, Some(next)))
        };
        match &tree.source {
            TreeSource::App { scope, .. } => match (stop, scope) {
                (Some(WalkStop::AppUnresponsive), _) => Some(Self::unresponsive()),
                (Some(WalkStop::AppLookupTimeout), TreeScope::Unresolved { .. }) => {
                    Some(Self::new(
                        "ax_app_launching: the app has not finished launching",
                        Some((
                            "wait",
                            "read it again in a moment, or with a larger timeout_ms",
                        )),
                    ))
                }
                (_, TreeScope::Unresolved { windows, error, .. }) => {
                    let evidence = match error {
                        Some((code, name)) => {
                            format!("reading its windows failed with {code} ({name})")
                        }
                        None => {
                            format!("none of its {windows} accessibility window(s) has this id")
                        }
                    };
                    Some(Self::new(
                        format!(
                            "{UNRESOLVED}: the app has this window, but {evidence}. Rows of its \
                             other windows are left out"
                        ),
                        Some((
                            "foreground",
                            "background input could reach another window of the app, so it is \
                             refused: read the window again, or act with \
                             delivery_mode:\"foreground\"",
                        )),
                    ))
                }
                (_, TreeScope::Matched) => nothing("ax_tree_empty"),
            },
            TreeSource::Window {
                barred: Some(bar), ..
            } => Some(Self::new(
                bar.why.clone(),
                Some(if bar.higher {
                    (
                        "elevate",
                        "the system blocks input to a window of a higher integrity level: run \
                         Cua Driver elevated",
                    )
                } else {
                    BY_PIXEL
                }),
            )),
            TreeSource::Window { legacy: true, .. } => Some(Self::new(
                "msaa_fallback_partial: only an older, partial tree could be read, which cannot \
                 prove a state",
                None,
            )),
            TreeSource::Window { .. } if empty && stop.is_some() => stopped(),
            TreeSource::Window { occluded: true, .. } => Some(Self::new(
                "chromium_occluded_possibly_stale: Chromium stops updating the tree of a window \
                 nobody can see. Uncover it before relying on its values",
                None,
            )),
            TreeSource::Window { .. } => nothing("ax_tree_empty"),
            TreeSource::Process(source) => {
                let unread = tree.nodes.empty && !source.trusted;
                let said = |why: &String| Some(Self::new(why.clone(), None));
                match &source.degraded {
                    Some(why) if source.withheld || unread => said(why),
                    _ if stop.is_some() && unread => stopped(),
                    _ if !bound => Some(Self::new(
                        "accessibility_window_identity_unproven: the rows are of the whole app, \
                         so they have no element tokens",
                        None,
                    )),
                    Some(why) if !source.trusted => said(why),
                    None if !source.trusted => Some(Self::new(
                        "x11_property_fallback_partial: AT-SPI was unavailable, so only the \
                         window's own properties were read",
                        None,
                    )),
                    _ if cold && stop == Some(WalkStop::Timeout) => Some(Self::new(
                        cold_start_timeout_reason("atspi", tree.walk.timeout_ms),
                        None,
                    )),
                    _ if empty && stop.is_some() => stopped(),
                    _ => nothing("atspi_tree_empty"),
                }
            }
        }
    }

    pub fn unresponsive() -> Self {
        Self::new(
            "app_unresponsive: the app does not answer accessibility requests",
            Some((
                "wait",
                "no input reaches it until its main thread is free again",
            )),
        )
    }
}

/// Publish how a walk went.
pub(crate) fn walk<S>(walked: &Walked<S>, facts: Option<&WindowFacts>, out: &mut Value) {
    let tree = &walked.tree;
    tree.walk.apply(out);
    match &tree.source {
        TreeSource::App {
            scope: TreeScope::Unresolved {
                seen: Some(seen), ..
            },
            ..
        } => out["ax_enumeration"] = json!(seen),
        TreeSource::Process(source) => {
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
            (Renderer::Web, NativeFacts::Macos { .. }) => {
                Some(BrowserChromeCaptureCoverage::MayBeIncomplete)
            }
            (Renderer::Web, NativeFacts::Windows { .. }) => {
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
    out["degraded_reason"] = json!(shortfall.reason);
    if let Some((next, reason)) = shortfall.next {
        out["escalation"] = json!({"recommended": next, "reason": reason});
    }
    if let Some(host) = shortfall.host {
        out["ax_host_window_id"] = json!(host.0);
    }
}

/// The text between `elements=N` and the tree: how long the walk took, the
/// worst warning, and a blank line.
pub(crate) fn preamble(
    walk: &WalkOutcome,
    source: &TreeSource,
    shortfall: Option<&Shortfall>,
) -> String {
    let mut text = format!(" walk_ms={}\n", walk.elapsed_ms);
    let atspi = match source {
        TreeSource::Process(source) => Some(source),
        _ => None,
    };
    if let Some(shortfall) = shortfall {
        text.push_str(&format!("⚠️ {}\n", shortfall.reason));
    } else if let Some(note) = walk.note() {
        text.push_str(&format!("{note}\n"));
    } else if let Some(why) = atspi.and_then(|source| source.frames_suppressed.as_ref()) {
        text.push_str(&format!("⚠️ element frames omitted: {why}\n"));
    } else if atspi.is_some_and(|source| !source.bounds_complete) {
        text.push_str(
            "⚠️ Some elements have no frame, because reading them ran out of time. Pass a larger \
             timeout_ms if you need them.\n",
        );
    }
    text.push('\n');
    text
}

/// A browser that has not built its page tree yet shows only its own controls
/// (#7698).
pub(crate) const PAGE_PENDING: &str = "The app has not published its page to accessibility yet, \
     so the tree may hold only the browser's own controls. Each read asks for it again: retry in \
     a moment, or relaunch the app with --force-renderer-accessibility.";

/// A row as `[N] Role "label"`.
pub(crate) fn focused_row(row: &Node<'_>) -> String {
    let label = row.title.or(row.description).or(row.automation_id);
    let label = label.map(|l| format!(" {}", Quoted(l))).unwrap_or_default();
    let index = row.index.unwrap_or_default();
    format!("[{index}] {}{label}", Role(row.role))
}

/// Pixels of a window on another Space can be old where its app draws them.
const OFF_SPACE: &str = "This window is on another Space, and its app may not draw while it is \
     hidden: this read can show an older state. Actions still reach it; confirm their effect once \
     the window is shown.";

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
                // AppKit keeps drawing there.
                if facts.renderer != Renderer::System {
                    out["off_space_staleness"] = json!(OFF_SPACE);
                    notes.push(OFF_SPACE.to_owned());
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
    let what = match open.kind {
        OpenKind::Dialog { modal, .. } => {
            let kind = if modal { "A modal dialog" } else { "A dialog" };
            let other = open.pid.filter(|owner| *owner != pid);
            let owner = other
                .map(|owner| format!(" of pid {owner}"))
                .unwrap_or_default();
            format!("{kind} \"{}\"{owner}", open.title)
        }
        OpenKind::Popup => "A popup".to_owned(),
    };
    format!(
        "{what} is open over this window: call get_window_state(pid={pid}, window_id={id}) to act \
         there."
    )
}

/// The reason of a capture that did not end in time.
pub(crate) const TIMED_OUT: &str = "timed_out";

/// What a later pixel action is told of an image that could not be taken.
pub(crate) fn shot_code(refusal: &Refusal) -> (&'static str, bool) {
    let fault = refusal.fault();
    let code = fault.map_or(RefusalCode::CaptureUnavailable, |fault| fault.code);
    let late = fault.is_some_and(|fault| fault.reason == Some(TIMED_OUT));
    (code.as_str(), late)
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
        capture: Option<(Vec<ShotAttempt>, Option<&Refusal>)>,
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
            out["capture_timed_out"] = json!(failure.is_some_and(|f| shot_code(f).1));
            if let (None, Some(last)) = (failure, attempts.last()) {
                out["capture_backend"] = json!(last.backend);
            }
        }
    }
}

#[cfg(test)]
mod tests;
