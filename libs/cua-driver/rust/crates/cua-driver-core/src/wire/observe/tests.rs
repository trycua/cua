// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::*;
use crate::{
    accessibility::Frame,
    os_backend::{AtspiSource, FrameMismatch, NativeTree},
};

const WINDOW: WindowTarget = WindowTarget {
    pid: crate::os_backend::Pid(42),
    window: WindowId(9),
};

/// A tree of this many rows that can be acted on.
struct Buttons(usize);

impl NativeTree for Buttons {
    fn rows(&self) -> Box<dyn Iterator<Item = Node<'_>> + '_> {
        Box::new((0..self.0).map(|index| Node {
            index: Some(index),
            role: "button",
            ..Default::default()
        }))
    }
}

fn read(buttons: usize, stop: Option<WalkStop>, source: TreeSource) -> RawTree<()> {
    RawTree {
        nodes: Box::new(Buttons(buttons)),
        snapshot: None,
        markdown: String::new(),
        walk: WalkOutcome {
            stop,
            ..WalkOutcome::timed_out(500, Duration::ZERO)
        },
        complete: true,
        page_pending: false,
        source,
    }
}

fn ax(scope: AxScope) -> TreeSource {
    TreeSource::Ax {
        scope,
        launch_wait: Duration::ZERO,
    }
}

const UNRESOLVED: AxScope = AxScope::Unresolved {
    windows: 2,
    error: None,
    seen: None,
};

fn uia(barred: Option<IntegrityBar>, msaa: bool, occluded: bool) -> TreeSource {
    TreeSource::Uia {
        barred,
        msaa,
        occluded,
    }
}

fn atspi() -> AtspiSource {
    AtspiSource {
        trusted: true,
        window_scoped: true,
        bounds_complete: true,
        ..Default::default()
    }
}

/// What a read of `tree` publishes about it.
fn published(tree: RawTree<()>, bound: bool, cold: bool) -> Value {
    let shortfall = Shortfall::of(&tree, bound, cold, OsCapabilities::default());
    let walked = Walked {
        tree,
        bound,
        shortfall,
        unanswered: None,
    };
    let mut out = json!({});
    walk(WINDOW, &walked, true, None, &mut out);
    out
}

/// An empty or partial tree is never presented as a window without controls:
/// each cause has its own name and, where one can work, the next thing to try.
#[test]
fn a_tree_that_shows_less_than_its_window_says_why() {
    use WalkStop::*;
    let higher = IntegrityBar::Higher("uia_uipi_blocked: elevated".to_owned());
    let reported = |why: &str| AtspiSource {
        trusted: false,
        degraded: Some(why.to_owned()),
        ..atspi()
    };
    let withheld = AtspiSource {
        withheld: true,
        ..reported("atspi_window_unscoped: no match")
    };
    let fallback = AtspiSource {
        trusted: false,
        ..atspi()
    };
    let known = [
        (read(0, None, ax(AxScope::Matched)), "ax_tree_empty", "px"),
        (
            read(0, None, ax(UNRESOLVED)),
            "ax_window_unresolved",
            "foreground",
        ),
        (
            read(0, Some(AppLookupTimeout), ax(UNRESOLVED)),
            "ax_app_launching",
            "foreground",
        ),
        (
            read(0, Some(AppUnresponsive), ax(UNRESOLVED)),
            "app_unresponsive",
            "wait",
        ),
        (
            read(0, None, uia(Some(higher), false, false)),
            "uia_uipi_blocked",
            "elevate",
        ),
        (
            read(3, None, uia(None, true, false)),
            "msaa_fallback_partial",
            "",
        ),
        (
            read(0, Some(Timeout), uia(None, false, true)),
            "PARTIAL TREE",
            "",
        ),
        (
            read(3, None, uia(None, false, true)),
            "chromium_occluded_possibly_stale",
            "",
        ),
        (
            read(0, None, uia(None, false, false)),
            "ax_tree_empty",
            "px",
        ),
        (
            read(0, None, TreeSource::Atspi(atspi())),
            "atspi_tree_empty",
            "px",
        ),
        (
            read(0, None, TreeSource::Atspi(withheld)),
            "atspi_window_unscoped",
            "",
        ),
        (
            read(
                0,
                Some(AppUnresponsive),
                TreeSource::Atspi(reported("atspi_app: retry")),
            ),
            "atspi_app: retry",
            "",
        ),
        (
            read(1, None, TreeSource::Atspi(fallback)),
            "x11_property_fallback_partial",
            "",
        ),
    ];
    for (tree, reason, next) in known {
        let out = published(tree, true, false);
        assert_eq!(out["degraded"], true, "{reason}");
        let said = out["degraded_reason"].as_str().unwrap();
        assert!(said.contains(reason), "{said}");
        assert_eq!(
            out["escalation"]["recommended"].as_str().unwrap_or(""),
            next
        );
    }
    for source in [
        ax(AxScope::Matched),
        uia(None, false, false),
        TreeSource::Atspi(atspi()),
    ] {
        let out = published(read(3, Some(NodeBudget), source), true, false);
        assert!(out.get("degraded").is_none(), "{out}");
        assert_eq!(out["truncation_reason"], "node_budget");
    }
}

#[test]
fn a_first_walk_that_ran_out_of_time_may_still_have_an_app_building_its_tree() {
    let tree = |stop| read(3, Some(stop), TreeSource::Atspi(atspi()));
    let cold = published(tree(WalkStop::Timeout), true, true);
    let reason = cold["degraded_reason"].as_str().unwrap();
    assert!(reason.starts_with("atspi_cold_start_timeout"), "{reason}");
    for (stop, bound, cold) in [
        (WalkStop::Timeout, true, false),
        (WalkStop::NodeBudget, true, true),
    ] {
        assert!(published(tree(stop), bound, cold).get("degraded").is_none());
    }
    // Rows of the whole app are worse than a late tree.
    let unscoped = published(tree(WalkStop::Timeout), false, true);
    let reason = unscoped["degraded_reason"].as_str().unwrap();
    assert!(reason.starts_with("accessibility_window_identity_unproven"));
}

/// A popup whose elements are in another window's tree names that window
/// (#7672).
#[test]
fn a_popup_names_the_window_that_holds_its_rows() {
    let walked = Walked {
        tree: read(0, None, ax(UNRESOLVED)),
        bound: false,
        shortfall: Some(Shortfall::Unresolved {
            windows: 2,
            error: Some((-25204, "kAXErrorCannotComplete")),
            host: Some(WindowId(77)),
        }),
        unanswered: None,
    };
    let mut out = json!({});
    walk(WINDOW, &walked, true, None, &mut out);
    assert_eq!(out["ax_host_window_id"], 77);
    let reason = out["degraded_reason"].as_str().unwrap();
    assert!(
        reason.contains("-25204 (kAXErrorCannotComplete)"),
        "{reason}"
    );
    for text in [&out["degraded_reason"], &out["escalation"]["reason"]] {
        assert!(text.as_str().unwrap().contains("window_id 77"), "{text}");
    }
}

/// The next rung never points at a screenshot the read does not have.
#[test]
fn an_elevated_window_is_only_shown_in_an_image_that_exists() {
    let barred = Shortfall::Barred(IntegrityBar::Higher("blocked".to_owned()));
    let (_, with) = barred.escalation(true).unwrap();
    let (_, without) = barred.escalation(false).unwrap();
    assert!(with.contains("the screenshot in this response"));
    assert!(without.contains("this response has none"));
}

#[test]
fn a_session_that_only_reaches_the_focused_window_is_not_sent_a_background_click() {
    let empty = |pixels_need_focus| Shortfall::Empty { pixels_need_focus };
    assert_eq!(empty(false).escalation(true).unwrap().0, "px");
    assert_eq!(empty(true).escalation(true).unwrap().0, "foreground");
}

/// The first line of the tree text goes on, and one warning at most follows.
#[test]
fn a_linux_tree_is_introduced_by_its_worst_warning() {
    let walk = |stop| WalkOutcome {
        stop,
        ..WalkOutcome::timed_out(500, Duration::from_millis(7))
    };
    let text = |stop, source: AtspiSource, shortfall: Option<Shortfall>| {
        preamble(&walk(stop), &TreeSource::Atspi(source), shortfall.as_ref())
    };
    assert_eq!(text(None, atspi(), None), " walk_ms=7\n\n");
    let withheld = AtspiSource {
        withheld: true,
        degraded: Some("atspi_window_unscoped: no match".to_owned()),
        bounds_complete: false,
        ..atspi()
    };
    let said = text(Some(WalkStop::Timeout), withheld, None);
    assert_eq!(said, " walk_ms=7\n⚠️ atspi_window_unscoped: no match\n\n");
    let late = AtspiSource {
        bounds_complete: false,
        ..atspi()
    };
    assert!(text(None, late, None).contains("bounds phase ran out of time"));
    let hidden = AtspiSource {
        frames_suppressed: Some("Wayland".to_owned()),
        ..atspi()
    };
    assert!(text(None, hidden, None).contains("element frames omitted: Wayland"));
    let cold = text(
        Some(WalkStop::Timeout),
        atspi(),
        Some(Shortfall::ColdTimeout),
    );
    assert!(cold.contains("PARTIAL TREE") && cold.contains("atspi_cold_start_timeout"));
}

#[test]
fn a_window_that_can_t_be_read_names_the_call_that_finds_one() {
    let said = |fault: WindowFault| window_fault((42, Some(9)), &fault);
    for (alive, next) in [
        (true, "with pid=42"),
        (false, "No process was found for pid 42"),
    ] {
        let (text, facts) = said(WindowFault::NotFound { pid_alive: alive });
        assert!(text.contains("No window with window_id 9 exists for pid 42"));
        assert!(text.contains("is stale or no longer running; refresh list_windows"));
        assert_eq!(facts["code"], "window_id_not_found");
        assert_eq!(facts["stale_pid_alive"], alive);
        assert!(facts["suggestion"].as_str().unwrap().contains(next));
    }
    let (text, facts) = said(WindowFault::OwnedBy {
        pid: crate::os_backend::Pid(7),
        app: Some("Finder".to_owned()),
    });
    assert!(text.contains("window_id 9 belongs to pid 7 (\"Finder\"), not pid 42"));
    assert!(text.contains("Re-call get_window_state with pid=7"));
    assert_eq!(facts["code"], "window_owner_pid_mismatch");
    assert_eq!(
        (&facts["owner_pid"], &facts["pid"]),
        (&json!(7), &json!(42))
    );
    let (_, facts) = said(WindowFault::Unanswered(Duration::from_secs(5)));
    assert_eq!(facts["code"], "windowserver_busy");
    assert_eq!(facts["waited_ms"], 5_000);
}

/// What an image that could not be taken costs the read: its place beside the
/// tree, or on Linux, where nothing explains it, the call.
#[test]
fn a_missing_image_is_reported_or_ends_the_call() {
    let on = |platform, fault: &ShotFault| shot_failure(platform, WINDOW, fault);
    let mismatch = ShotFault::Mismatch(FrameMismatch {
        window: (500., 400.),
        image: (1100, 880),
        scale: (2.2, 2.2),
    });
    let late = ShotFault::TimedOut(Duration::from_secs(5));
    let say = |text: &str| text.to_owned();
    for (fault, code) in [
        (ShotFault::Gone, "px_window_not_found"),
        (mismatch, "px_frame_mismatch"),
        (late, "px_capture_unavailable"),
        (ShotFault::Locked(say("screen_locked: x")), "screen_locked"),
    ] {
        let failure = on(Platform::Macos, &fault).unwrap();
        assert_eq!((failure.code, &failure.error["code"]), (code, &json!(code)));
        assert_eq!(failure.error["window_id"], 9);
        assert_eq!(failure.timed_out, matches!(fault, ShotFault::TimedOut(_)));
        let note = failure.note.unwrap();
        let timed_out = failure.timed_out;
        assert!(note.contains(&format!("({code}, capture_timed_out={timed_out})")));
    }
    for (fault, code) in [
        (ShotFault::Locked(say("locked")), "screen_locked"),
        (ShotFault::Minimized(say("hidden")), "window_minimized"),
        (
            ShotFault::Unidentified(say("which?")),
            "surface_identity_unproven",
        ),
    ] {
        assert_eq!(on(Platform::Linux, &fault).unwrap().error["code"], code);
    }
    let gone = on(Platform::Linux, &ShotFault::Gone).unwrap_err();
    assert!(gone.to_string().contains("stale or no longer running"));
    let ended = on(Platform::Linux, &ShotFault::Failed(say("no X"))).unwrap_err();
    let text = "Capture error: window screenshot failed for window 9: no X";
    assert_eq!(ended.to_string(), text);
    let windows = on(Platform::Windows, &ShotFault::Failed(say("no DC"))).unwrap();
    assert_eq!(windows.error, "no DC");
    assert_eq!(windows.note.unwrap(), "screenshot unavailable: no DC");
}

fn facts(native: NativeFacts) -> WindowFacts {
    WindowFacts {
        app: String::new(),
        title: "Editor".to_owned(),
        frame: None,
        scale: None,
        renderer: Renderer::Chromium,
        native,
    }
}

fn described(facts: WindowFacts) -> (Value, Vec<String>) {
    let (mut out, mut notes) = (json!({}), Vec::new());
    window_facts(5, &facts, &mut out, &mut notes);
    (out, notes)
}

/// Each window that is open over the one being read is listed with the call
/// that acts on it.
#[test]
fn a_dialog_and_a_popup_name_the_call_that_acts_on_them() {
    let open = |id, pid, title: &str, kind| OpenWindow {
        id: WindowId(id),
        pid: Some(pid),
        title: title.to_owned(),
        frame: Frame::Pixels(10, 30, 200, 400),
        kind,
    };
    let dialog = |modal| OpenKind::Dialog {
        of: WindowId(3),
        modal,
    };
    let (out, notes) = described(facts(NativeFacts::Linux {
        popup: false,
        over: vec![
            open(71, 5, "Position and Size", dialog(true)),
            open(90, 999, "Export Image", dialog(false)),
            open(72, 5, "", OpenKind::Popup),
        ],
    }));
    assert_eq!(out["dialogs"][0]["transient_for"], 3);
    assert!(out["dialogs"][0].get("owning_pid").is_none());
    assert_eq!(out["dialogs"][1]["owning_pid"], 999);
    assert_eq!(out["popups"][0]["bounds"]["height"], 400);
    assert_eq!(out["popups"].as_array().unwrap().len(), 1);
    let note = notes.concat();
    assert_eq!(out["follow_up"], note);
    for part in [
        "dialog \"Position and Size\" (window_id 71, transient of window 3, modal)",
        "get_window_state(pid=5, window_id=71)",
        "owned by a different process pid 999, not pid 5",
        "popup (window_id 72, bounds x=10 y=30 200x400)",
    ] {
        assert!(note.contains(part), "{note}");
    }
}

#[test]
fn a_window_on_another_space_can_show_old_pixels() {
    let on = |on_current_space| described(facts(NativeFacts::Macos { on_current_space }));
    let (out, notes) = on(Some(false));
    assert_eq!(out["on_current_space"], false);
    assert_eq!(out["off_space_staleness"], notes[0]);
    // A Space that is not known is not a reason to doubt the pixels.
    for unknown in [Some(true), None] {
        let (out, notes) = on(unknown);
        assert!(out.get("off_space_staleness").is_none() && notes.is_empty());
    }
    let native = facts(NativeFacts::Macos {
        on_current_space: Some(false),
    });
    let (_, notes) = described(WindowFacts {
        renderer: Renderer::System,
        ..native
    });
    assert!(notes.is_empty(), "AppKit keeps drawing there");
}

#[test]
fn a_window_behind_its_own_dialog_says_that_it_is_disabled() {
    let owned = vec![(WindowId(12), "Save As".to_owned())];
    let (out, _) = described(facts(NativeFacts::Windows {
        owned,
        enabled: false,
    }));
    assert_eq!(out["window_enabled"], false);
    assert_eq!(
        out["owned_windows"],
        json!([{"window_id": 12, "title": "Save As"}])
    );
}
