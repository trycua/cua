// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::*;
use crate::{
    accessibility::{Frame, TreeText},
    os_backend::{IntegrityBar, NativeTree, ProcessTree},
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
        text: TreeText::default(),
        walk: WalkOutcome {
            stop,
            ..WalkOutcome::timed_out(500, Duration::ZERO)
        },
        complete: true,
        page_pending: false,
        source,
    }
}

fn ax(scope: TreeScope) -> TreeSource {
    TreeSource::App {
        scope,
        launch_wait: Duration::ZERO,
    }
}

const UNRESOLVED: TreeScope = TreeScope::Unresolved {
    windows: 2,
    error: None,
    seen: None,
};

fn uia(barred: Option<IntegrityBar>, legacy: bool, occluded: bool) -> TreeSource {
    TreeSource::Window {
        barred,
        legacy,
        occluded,
    }
}

fn atspi() -> ProcessTree {
    ProcessTree {
        trusted: true,
        window_scoped: true,
        bounds_complete: true,
        ..Default::default()
    }
}

/// What a read of `tree` publishes about it.
fn published(tree: RawTree<()>, bound: bool, cold: bool) -> Value {
    let shortfall = Shortfall::of(&tree, bound, cold, OsCapabilities::MACOS);
    let walked = Walked {
        tree,
        bound,
        shortfall,
        unanswered: None,
    };
    let mut out = json!({});
    walk(&walked, None, &mut out);
    out
}

/// An empty or partial tree is never presented as a window without controls:
/// each cause has its own name and, where one can work, the next thing to try.
#[test]
fn a_tree_that_shows_less_than_its_window_says_why() {
    use WalkStop::*;
    let higher = IntegrityBar {
        higher: true,
        why: "uia_uipi_blocked: elevated".to_owned(),
    };
    let reported = |why: &str| ProcessTree {
        trusted: false,
        degraded: Some(why.to_owned()),
        ..atspi()
    };
    let withheld = ProcessTree {
        withheld: true,
        ..reported("atspi_window_unscoped: no match")
    };
    let fallback = ProcessTree {
        trusted: false,
        ..atspi()
    };
    let known = [
        (read(0, None, ax(TreeScope::Matched)), "ax_tree_empty", "px"),
        (
            read(0, None, ax(UNRESOLVED)),
            "ax_window_unresolved",
            "foreground",
        ),
        (
            read(0, Some(AppLookupTimeout), ax(UNRESOLVED)),
            "ax_app_launching",
            "wait",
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
            "timeout",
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
            read(0, None, TreeSource::Process(atspi())),
            "atspi_tree_empty",
            "px",
        ),
        (
            read(0, None, TreeSource::Process(withheld)),
            "atspi_window_unscoped",
            "",
        ),
        (
            read(
                0,
                Some(AppUnresponsive),
                TreeSource::Process(reported("atspi_app: retry")),
            ),
            "atspi_app: retry",
            "",
        ),
        (
            read(1, None, TreeSource::Process(fallback)),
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
        ax(TreeScope::Matched),
        uia(None, false, false),
        TreeSource::Process(atspi()),
    ] {
        let out = published(read(3, Some(NodeBudget), source), true, false);
        assert!(out.get("degraded").is_none(), "{out}");
        assert_eq!(out["truncation_reason"], "node_budget");
    }
}

#[test]
fn a_first_walk_that_ran_out_of_time_may_still_have_an_app_building_its_tree() {
    let tree = |stop| read(3, Some(stop), TreeSource::Process(atspi()));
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
    let scope = TreeScope::Unresolved {
        windows: 2,
        error: Some((-25204, "kAXErrorCannotComplete")),
        seen: None,
    };
    let tree = read(0, None, ax(scope));
    let mut shortfall = Shortfall::of(&tree, false, false, OsCapabilities::MACOS).unwrap();
    shortfall.held_by(WindowId(77));
    let walked = Walked {
        tree,
        bound: false,
        shortfall: Some(shortfall),
        unanswered: None,
    };
    let mut out = json!({});
    walk(&walked, None, &mut out);
    assert_eq!(out["ax_host_window_id"], 77);
    let reason = out["degraded_reason"].as_str().unwrap();
    assert!(
        reason.contains("-25204 (kAXErrorCannotComplete)"),
        "{reason}"
    );
    assert!(reason.contains("window_id 77"), "{reason}");
}

#[test]
fn a_session_that_only_reaches_the_focused_window_is_not_sent_a_background_click() {
    let next = |pixels_need_focus| {
        let os = OsCapabilities {
            pixels_need_focus,
            ..OsCapabilities::LINUX
        };
        let tree = read(0, None, TreeSource::Process(atspi()));
        Shortfall::of(&tree, true, false, os)
            .unwrap()
            .next
            .unwrap()
            .0
    };
    assert_eq!((next(false), next(true)), ("px", "foreground"));
}

/// The first line of the tree text goes on, and one warning at most follows.
#[test]
fn a_linux_tree_is_introduced_by_its_worst_warning() {
    let walk = |stop| WalkOutcome {
        stop,
        ..WalkOutcome::timed_out(500, Duration::from_millis(7))
    };
    let text = |stop, source: ProcessTree, shortfall: Option<Shortfall>| {
        preamble(
            &walk(stop),
            &TreeSource::Process(source),
            shortfall.as_ref(),
        )
    };
    assert_eq!(text(None, atspi(), None), " walk_ms=7\n\n");
    let withheld = Some(Shortfall::new("atspi_window_unscoped: no match", None));
    let said = text(Some(WalkStop::Timeout), atspi(), withheld);
    assert_eq!(said, " walk_ms=7\n⚠️ atspi_window_unscoped: no match\n\n");
    let late = ProcessTree {
        bounds_complete: false,
        ..atspi()
    };
    assert!(text(None, late, None).contains("Some elements have no frame"));
    let hidden = ProcessTree {
        frames_suppressed: Some("Wayland".to_owned()),
        ..atspi()
    };
    assert!(text(None, hidden, None).contains("element frames omitted: Wayland"));
    assert!(text(Some(WalkStop::Timeout), atspi(), None).contains("timeout"));
}

fn facts(native: NativeFacts) -> WindowFacts {
    WindowFacts {
        app: String::new(),
        title: "Editor".to_owned(),
        frame: None,
        scale: None,
        renderer: Renderer::Web,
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
        "A modal dialog \"Position and Size\" is open",
        "get_window_state(pid=5, window_id=71)",
        "\"Export Image\" of pid 999",
        "A popup is open",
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
