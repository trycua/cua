// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Which of an app's windows a caller can use. WindowServer lists every
//! surface an app draws. Accessibility says which of them are windows, sheets
//! or popups, and which are only decoration.

use crate::ax::{
    bindings::{self, AXUIElementRef, Ax},
    exact_target::{self, AxWindowId},
};
use crate::windows::{overlap_area, WindowDescription, WindowInfo};
use cua_driver_contract::WindowKind;
use std::collections::{HashMap, HashSet};

/// Per-call Accessibility timeout, in seconds. A hung app must not stall a
/// window list or the event loop for the 2-6 s default.
pub(crate) const AX_READ_TIMEOUT_SECONDS: f32 = 0.2;

/// What one app's Accessibility tree says about its windows.
#[derive(Default)]
struct AxWindows {
    /// Whether every source answered. Absence from a partial list proves
    /// nothing.
    complete: bool,
    listed: HashSet<u32>,
    /// Each window with the sheets attached to it.
    sheets: Vec<(u32, Vec<u32>)>,
    popups: HashSet<u32>,
}

impl AxWindows {
    fn read(pid: i32, popup_shaped: &HashSet<u32>) -> Option<Self> {
        // SAFETY: the application and each window are owned for their reads.
        unsafe {
            if !bindings::AXIsProcessTrusted() {
                return None;
            }
            let app = Ax::app_within(pid, AX_READ_TIMEOUT_SECONDS)?;
            // Some apps expose a window only through AXChildren.
            let (windows, complete) = bindings::copy_ax_window_union(*app, pid, None);
            let mut read = Self {
                complete,
                ..Self::default()
            };
            for window in windows {
                window.set_timeout(AX_READ_TIMEOUT_SECONDS);
                let Some(id) = bindings::ax_get_window_id(*window) else {
                    continue;
                };
                read.listed.insert(id);
                let sheets: Vec<u32> = exact_target::attached_sheets(*window)
                    .iter()
                    .filter_map(|sheet| bindings::ax_get_window_id(**sheet))
                    .filter(|sheet| *sheet != id)
                    .collect();
                if !sheets.is_empty() {
                    read.sheets.push((id, sheets));
                }
                if popup_shaped.contains(&id) && is_passive_popup(*window, pid, id) {
                    read.popups.insert(id);
                }
            }
            Some(read)
        }
    }

    fn sheet_parent(&self, id: u32) -> Option<u32> {
        let mut parents = self.sheets.iter().filter(|(_, ids)| ids.contains(&id));
        parents.next().map(|(parent, _)| *parent)
    }
}

/// Classify `windows` and drop those no tool can read, move or focus. A sheet
/// attached to a visible window is on screen with it, whatever WindowServer
/// reports, and is added when the list left it out.
///
/// `spaces_known` says the Space query worked. Without it a window on another
/// Space looks like an unmapped off-screen window.
/// When `all_descriptions` is `Some`, it must be the unfiltered
/// `kCGWindowListExcludeDesktopElements` snapshot (every layer and owner,
/// including off-screen windows) from the same enumeration so sharing-indicator
/// detection avoids a second full window-list query. When `None` (for example
/// on-screen-only enumerations), sharing-indicator detection fetches the full
/// list on demand if any window is indicator-shaped.
pub(crate) fn classify(
    windows: &mut Vec<WindowInfo>,
    spaces_known: bool,
    all_descriptions: Option<&[WindowDescription]>,
) {
    classify_with_snapshots(windows, spaces_known, all_descriptions, None);
}

/// Like [`classify`], also accepting an unfiltered on-screen-only
/// `kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements`
/// snapshot from the same enumeration. When `all_descriptions` is `None` and
/// `on_screen_descriptions` is `Some`, indicator-shaped windows are matched
/// against the on-screen snapshot first; the full all-windows list is fetched
/// only if at least one indicator-shaped window remains unmatched (preserving
/// detection when AppKit's theme-widget service window is reported off-screen).
pub(crate) fn classify_with_snapshots(
    windows: &mut Vec<WindowInfo>,
    spaces_known: bool,
    all_descriptions: Option<&[WindowDescription]>,
    on_screen_descriptions: Option<&[WindowDescription]>,
) {
    classify_with(
        windows,
        spaces_known,
        AxWindows::read,
        crate::windows::describe_window,
    );
    mark_sharing_indicators(
        windows,
        all_descriptions,
        on_screen_descriptions,
        crate::windows::window_sharing_indicator_ids_in,
        crate::windows::window_sharing_indicator_ids,
    );
}

fn apply_sharing_indicators(windows: &mut [WindowInfo], indicators: &HashSet<u32>) {
    for window in windows {
        if indicators.contains(&window.window_id) {
            window.kind = WindowKind::SharingIndicator;
        }
    }
}

fn mark_sharing_indicators(
    windows: &mut [WindowInfo],
    all_descriptions: Option<&[WindowDescription]>,
    on_screen_descriptions: Option<&[WindowDescription]>,
    from_descriptions: impl FnOnce(&[WindowDescription]) -> HashSet<u32>,
    fetch_live: impl FnOnce() -> HashSet<u32>,
) {
    if !windows.iter().any(crate::windows::is_indicator_shaped) {
        return;
    }
    if let Some(descriptions) = all_descriptions {
        let indicators = from_descriptions(descriptions);
        apply_sharing_indicators(windows, &indicators);
        return;
    }
    if let Some(descriptions) = on_screen_descriptions {
        let indicators = from_descriptions(descriptions);
        apply_sharing_indicators(windows, &indicators);
        if !windows.iter().any(|window| {
            crate::windows::is_indicator_shaped(window)
                && window.kind != WindowKind::SharingIndicator
        }) {
            return;
        }
    }
    let indicators = fetch_live();
    apply_sharing_indicators(windows, &indicators);
}

fn classify_with(
    windows: &mut Vec<WindowInfo>,
    spaces_known: bool,
    mut read: impl FnMut(i32, &HashSet<u32>) -> Option<AxWindows>,
    describe: impl Fn(u32) -> Option<WindowDescription>,
) {
    // Accessibility is asked only about an app that owns a window whose shape
    // leaves its kind open.
    let mut unclear = HashMap::<i32, HashSet<u32>>::new();
    for window in windows.iter() {
        if is_popup_shaped(window) && has_visible_sibling(windows, window) {
            unclear
                .entry(window.pid)
                .or_default()
                .insert(window.window_id);
        } else if spaces_known && is_unmapped_offscreen_candidate(window) {
            unclear.entry(window.pid).or_default();
        }
    }
    for (pid, popup_shaped) in unclear {
        let Some(ax) = read(pid, &popup_shaped) else {
            continue;
        };
        let bounds_of = |id| {
            let listed = windows.iter().find(|window| window.window_id == id);
            listed
                .map(|window| window.bounds.clone())
                .or_else(|| describe(id).map(|window| window.bounds))
        };
        let sheet_bounds: Vec<_> = ax
            .sheets
            .iter()
            .flat_map(|(parent, sheets)| std::iter::once(parent).chain(sheets))
            .filter_map(|id| bounds_of(*id))
            .collect();
        for window in windows.iter_mut().filter(|window| window.pid == pid) {
            let unlisted = ax.complete && !ax.listed.contains(&window.window_id);
            window.kind = if ax.sheet_parent(window.window_id).is_some() {
                WindowKind::ModalOrSheet
            } else if ax.popups.contains(&window.window_id) {
                WindowKind::TransientPopup
            } else if unlisted
                && (spaces_known && is_unmapped_offscreen_candidate(window)
                    // The glass drawn behind an attached sheet (#10317).
                    || popup_shaped.contains(&window.window_id)
                        && sheet_bounds
                            .iter()
                            .any(|sheet| overlap_area(sheet, &window.bounds) > 0.0))
            {
                WindowKind::BackdropIgnore
            } else {
                WindowKind::Normal
            };
        }
        for (parent, sheets) in &ax.sheets {
            for sheet in sheets {
                show_sheet(windows, *parent, *sheet, &describe);
            }
        }
    }
    windows.retain(|window| window.kind != WindowKind::BackdropIgnore);
}

/// Place `sheet` directly in front of the visible window it is attached to.
fn show_sheet(
    windows: &mut Vec<WindowInfo>,
    parent: u32,
    sheet: u32,
    describe: impl Fn(u32) -> Option<WindowDescription>,
) {
    let position = |windows: &[WindowInfo], id| windows.iter().position(|w| w.window_id == id);
    let listed = position(windows, sheet);
    if listed.is_some_and(|at| windows[at].is_on_screen)
        || !position(windows, parent).is_some_and(|at| windows[at].is_on_screen)
    {
        return;
    }
    let (title, bounds, layer) = match listed.map(|at| windows.remove(at)) {
        Some(row) => (row.title, row.bounds, row.layer),
        None => match describe(sheet) {
            Some(live) => (live.title, live.bounds, live.layer),
            None => return,
        },
    };
    let at = position(windows, parent).expect("the parent is listed");
    windows.insert(
        at,
        WindowInfo {
            window_id: sheet,
            title,
            bounds,
            layer,
            kind: WindowKind::ModalOrSheet,
            ..windows[at].clone()
        },
    );
}

/// Off screen and either in no Space or still reported on the active Space:
/// an AppKit-internal helper or a window retained briefly by WindowServer after
/// closing, which can still keep its last `kCGWindowName` title and active
/// Space membership after leaving Accessibility. A window on another Space
/// (`on_current_space == Some(false)`) or with an unresolved non-empty Space
/// set (`on_current_space == None`) stays untouched without reading
/// Accessibility, and a live minimized or hidden window on the active Space
/// stays listed in Accessibility (#4525, #10359).
fn is_unmapped_offscreen_candidate(window: &WindowInfo) -> bool {
    !window.is_on_screen
        && (window.space_ids.as_ref().is_none_or(Vec::is_empty)
            || window.on_current_space == Some(true))
}

fn is_popup_shaped(window: &WindowInfo) -> bool {
    window.is_on_screen && untitled_at_normal_level(window.window_id, window.layer, &window.title)
}

fn has_visible_sibling(windows: &[WindowInfo], window: &WindowInfo) -> bool {
    windows.iter().any(|other| {
        other.is_on_screen && other.pid == window.pid && other.window_id != window.window_id
    })
}

fn untitled_at_normal_level(id: u32, layer: i32, title: &str) -> bool {
    id != 0 && layer == 0 && title.trim().is_empty()
}

/// Whether a window that `pid` just opened is a passive popup.
///
/// # Safety
///
/// `element` must be a live element with a short messaging timeout.
pub(crate) unsafe fn opens_passively(
    element: AXUIElementRef,
    pid: i32,
    info: &WindowDescription,
) -> bool {
    info.pid == pid
        && untitled_at_normal_level(info.window_id, info.layer, &info.title)
        && is_passive_popup(element, pid, info.window_id)
}

/// One Accessibility attribute, with an explicitly absent one kept apart from
/// a failed read.
#[derive(Clone, Debug, PartialEq)]
enum Fact {
    Text(String),
    Flag(bool),
    Absent,
    Unknown,
}

impl Fact {
    unsafe fn read(element: AXUIElementRef, name: &str) -> Self {
        match bindings::read_attr(element, name) {
            Err(error) if bindings::is_absent_value_error(error) => Self::Absent,
            Ok(Some(value)) => bindings::string_of(&value)
                .map(Self::Text)
                .or_else(|| bindings::bool_of(&value).map(Self::Flag))
                .unwrap_or(Self::Unknown),
            _ => Self::Unknown,
        }
    }

    fn is(&self, text: &str) -> bool {
        matches!(self, Self::Text(value) if value == text)
    }
}

unsafe fn is_passive_popup(element: AXUIElementRef, pid: i32, id: u32) -> bool {
    is_passive_popup_with(
        id,
        |name| Fact::read(element, name),
        || {
            let app = Ax::app_within(pid, AX_READ_TIMEOUT_SECONDS)?;
            let window = bindings::copy_element_attr(*app, "AXFocusedWindow")?;
            window.set_timeout(AX_READ_TIMEOUT_SECONDS);
            exact_target::owning_window_id(*window)
        },
    )
}

/// True only for a window proven to be a nonmodal, untitled, chrome-less
/// `AXUnknown` popup (Chrome's omnibox suggestions) while another window of
/// the same app keeps focus. An attribute that cannot be read fails closed,
/// so real windows, dialogs and focus-taking bubbles stay visible. Each read
/// is a round trip to the app, so the first failed check ends them.
fn is_passive_popup_with(
    id: u32,
    mut read: impl FnMut(&'static str) -> Fact,
    focused_window: impl FnOnce() -> Option<AxWindowId>,
) -> bool {
    read("AXModal") == Fact::Flag(false)
        && read("AXRole").is("AXWindow")
        && read("AXSubrole").is("AXUnknown")
        && match read("AXTitle") {
            Fact::Text(title) => title.trim().is_empty(),
            title => title == Fact::Absent,
        }
        && read("AXMain") == Fact::Flag(false)
        && read("AXFocused") == Fact::Flag(false)
        && read("AXCloseButton") == Fact::Absent
        && focused_window().is_some_and(|focused| focused.own != 0 && !focused.is(id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::windows::WindowBounds;

    const APP: i32 = 3018;

    fn window(window_id: u32, on_screen: bool, title: &str) -> WindowInfo {
        WindowInfo {
            window_id,
            pid: APP,
            app_name: "App".into(),
            title: title.into(),
            bounds: WindowBounds {
                x: 100.0,
                y: 100.0,
                width: 420.0,
                height: 272.0,
            },
            layer: 0,
            z_index: on_screen.then_some(0),
            is_on_screen: on_screen,
            current_space_id: Some(1),
            on_current_space: Some(on_screen),
            space_ids: Some(if on_screen { vec![1] } else { vec![] }),
            kind: WindowKind::Normal,
        }
    }

    fn sized(mut window: WindowInfo, x: f64, y: f64, width: f64, height: f64) -> WindowInfo {
        window.bounds = WindowBounds {
            x,
            y,
            width,
            height,
        };
        window
    }

    fn ax(listed: &[u32], sheets: &[(u32, &[u32])]) -> AxWindows {
        AxWindows {
            complete: true,
            listed: listed.iter().copied().collect(),
            sheets: sheets
                .iter()
                .map(|(window, sheets)| (*window, sheets.to_vec()))
                .collect(),
            popups: HashSet::new(),
        }
    }

    fn describe(window: &WindowInfo) -> WindowDescription {
        WindowDescription {
            window_id: window.window_id,
            pid: window.pid,
            app_name: window.app_name.clone(),
            title: window.title.clone(),
            bounds: window.bounds.clone(),
            layer: window.layer,
            is_on_screen: window.is_on_screen,
            alpha: 1.0,
        }
    }

    fn kinds(windows: &[WindowInfo]) -> Vec<(u32, WindowKind)> {
        windows.iter().map(|w| (w.window_id, w.kind)).collect()
    }

    /// #10317 on macOS 27: an alert over window 651. WindowServer reports the
    /// `_NSAlertPanel` (652) off screen and in no Space, and lists the
    /// `_NSGlassEffectWindow` drawn behind it (653), which AX does not know.
    #[test]
    fn an_attached_alert_is_listed_instead_of_its_glass_backdrop() {
        use WindowKind::{ModalOrSheet, Normal};
        let main = window(651, true, "Document");
        let alert = sized(window(652, false, ""), 180.0, 150.0, 260.0, 96.0);
        let glass = sized(window(653, true, ""), 105.0, 113.0, 410.0, 246.0);
        let default_list = vec![glass.clone(), main.clone()];
        let full_list = vec![glass, main, alert.clone()];
        for mut windows in [default_list, full_list] {
            let mut asked = 0;
            classify_with(
                &mut windows,
                true,
                |pid, popup_shaped| {
                    asked += 1;
                    assert_eq!((pid, popup_shaped), (APP, &HashSet::from([653])));
                    Some(ax(&[651], &[(651, &[652])]))
                },
                |id| (id == 652).then(|| describe(&alert)),
            );
            assert_eq!(asked, 1, "one Accessibility read per app");
            assert_eq!(kinds(&windows), [(652, ModalOrSheet), (651, Normal)]);
            let sheet = &windows[0];
            assert!(sheet.is_on_screen && sheet.on_current_space == Some(true));
            assert_eq!(sheet.space_ids, windows[1].space_ids);
            assert_eq!(sheet.bounds, alert.bounds);
            crate::windows::normalize_z_indices(&mut windows);
            assert_eq!(
                [windows[0].z_index, windows[1].z_index],
                [Some(1), Some(0)],
                "the sheet is in front"
            );
        }
    }

    #[test]
    fn a_backdrop_needs_a_sheet_and_a_complete_accessibility_read() {
        let list = || vec![window(653, true, ""), window(651, true, "Document")];
        let partial = AxWindows {
            complete: false,
            ..ax(&[651], &[(651, &[652])])
        };
        let elsewhere = sized(window(653, true, ""), 2000.0, 100.0, 50.0, 50.0);
        for (mut windows, answer) in [
            (list(), None),
            (list(), Some(partial)),
            (list(), Some(ax(&[651], &[]))),
            (list(), Some(ax(&[651, 653], &[(651, &[652])]))),
            (
                vec![elsewhere, window(651, true, "Document")],
                Some(ax(&[651], &[(651, &[652])])),
            ),
        ] {
            let mut answer = Some(answer);
            classify_with(&mut windows, true, |_, _| answer.take()?, |_| None);
            assert_eq!(
                kinds(&windows),
                [(653, WindowKind::Normal), (651, WindowKind::Normal)]
            );
        }
    }

    #[test]
    fn a_sheet_stays_off_screen_with_its_parent() {
        let mut windows = vec![window(652, false, ""), window(651, false, "Document")];
        classify_with(
            &mut windows,
            true,
            |_, _| Some(ax(&[651], &[(651, &[652])])),
            |_| None,
        );
        assert_eq!(
            kinds(&windows),
            [(652, WindowKind::ModalOrSheet), (651, WindowKind::Normal)]
        );
        assert!(!windows[0].is_on_screen);
    }

    #[test]
    fn only_helpers_that_accessibility_leaves_out_are_dropped() {
        // #4525: TextEdit's off-screen, untitled, Space-less AppKit helpers.
        let list = || {
            vec![
                window(58, true, "Untitled"),
                window(57, false, ""),
                window(55, false, ""),
            ]
        };
        let classified = |spaces_known, answer: fn() -> Option<AxWindows>| {
            let mut windows = list();
            classify_with(&mut windows, spaces_known, |_, _| answer(), |_| None);
            windows.iter().map(|w| w.window_id).collect::<Vec<_>>()
        };
        assert_eq!(classified(true, || Some(ax(&[58, 57], &[]))), [58, 57]);
        assert_eq!(classified(true, || None), [58, 57, 55]);
        assert_eq!(
            classified(false, || panic!("AX must not be read")),
            [58, 57, 55]
        );

        let mut off_space = window(1, false, "");
        off_space.space_ids = Some(vec![4]);
        let mut off_space_titled = window(2, false, "Notes");
        off_space_titled.space_ids = Some(vec![4]);
        let mut windows = vec![off_space, off_space_titled, window(3, true, "")];
        classify_with(
            &mut windows,
            true,
            |_, _| panic!("AX must not be read"),
            |_| None,
        );
        assert_eq!(windows.len(), 3);
    }

    #[test]
    fn closed_titled_offscreen_windows_without_space_are_dropped_while_live_ones_stay() {
        let on_screen = window(10, true, "Current Page");
        let mut ghost_none = window(11, false, "Closed Page");
        ghost_none.space_ids = None;
        let ghost_empty = window(12, false, "Another Closed Page");
        let mut minimized_none = window(13, false, "Minimized Window");
        minimized_none.space_ids = None;
        let mut other_space = window(14, false, "Other Space Window");
        other_space.space_ids = Some(vec![4]);
        let list = || {
            vec![
                on_screen.clone(),
                ghost_none.clone(),
                ghost_empty.clone(),
                minimized_none.clone(),
                other_space.clone(),
            ]
        };

        let mut windows = list();
        classify_with(
            &mut windows,
            true,
            |_, _| Some(ax(&[10, 13], &[])),
            |_| None,
        );
        assert_eq!(
            kinds(&windows),
            [
                (10, WindowKind::Normal),
                (13, WindowKind::Normal),
                (14, WindowKind::Normal),
            ]
        );

        // Partial AX read, missing AX read, or unknown Space metadata all fail safe.
        let mut partial_windows = list();
        classify_with(
            &mut partial_windows,
            true,
            |_, _| {
                Some(AxWindows {
                    complete: false,
                    ..ax(&[10, 13], &[])
                })
            },
            |_| None,
        );
        assert_eq!(partial_windows.len(), 5);

        let mut no_ax_windows = list();
        classify_with(&mut no_ax_windows, true, |_, _| None, |_| None);
        assert_eq!(no_ax_windows.len(), 5);

        let mut no_spaces_windows = list();
        classify_with(
            &mut no_spaces_windows,
            false,
            |_, _| panic!("AX must not be read when Spaces are unknown"),
            |_| None,
        );
        assert_eq!(no_spaces_windows.len(), 5);
    }

    #[test]
    fn closed_offscreen_windows_on_current_space_are_dropped_while_live_ones_stay() {
        let off_screen_on_space = |id, title, space| {
            let mut w = window(id, false, title);
            w.space_ids = Some(vec![space]);
            w.current_space_id = Some(space);
            w.on_current_space = Some(true);
            w
        };
        let visible = window(20, true, "Active Tab");
        let closed_titled = off_screen_on_space(21, "Closed Safari Page", 1);
        let closed_untitled = off_screen_on_space(22, "", 1);
        let mut closed_spanning = window(23, false, "Pinned Closed Page");
        closed_spanning.space_ids = Some(vec![1, 4]);
        closed_spanning.current_space_id = Some(1);
        closed_spanning.on_current_space = Some(true);
        let closed_secondary_display = off_screen_on_space(24, "Secondary Display Closed", 9);
        let minimized = off_screen_on_space(25, "Minimized Window", 1);
        let hidden = off_screen_on_space(26, "Hidden Window", 1);
        let sheet = off_screen_on_space(27, "Save", 1);
        let mut other_space = window(28, false, "Other Space");
        other_space.space_ids = Some(vec![4]);
        other_space.on_current_space = Some(false);
        let mut unresolved_space = window(29, false, "Unresolved Space");
        unresolved_space.space_ids = Some(vec![7]);
        unresolved_space.current_space_id = None;
        unresolved_space.on_current_space = None;

        let list = || {
            vec![
                visible.clone(),
                closed_titled.clone(),
                closed_untitled.clone(),
                closed_spanning.clone(),
                closed_secondary_display.clone(),
                minimized.clone(),
                hidden.clone(),
                sheet.clone(),
                other_space.clone(),
                unresolved_space.clone(),
            ]
        };

        let mut windows = list();
        let mut asked = 0;
        classify_with(
            &mut windows,
            true,
            |pid, _| {
                assert_eq!(pid, APP);
                asked += 1;
                Some(ax(&[20, 25, 26], &[(20, &[27])]))
            },
            |_| None,
        );
        assert_eq!(asked, 1, "one Accessibility read per candidate pid");
        assert_eq!(
            kinds(&windows),
            [
                (27, WindowKind::ModalOrSheet),
                (20, WindowKind::Normal),
                (25, WindowKind::Normal),
                (26, WindowKind::Normal),
                (28, WindowKind::Normal),
                (29, WindowKind::Normal),
            ]
        );

        // Partial AX, missing AX, or unknown Space metadata all fail safe.
        let mut partial = list();
        classify_with(
            &mut partial,
            true,
            |_, _| {
                Some(AxWindows {
                    complete: false,
                    ..ax(&[20], &[])
                })
            },
            |_| None,
        );
        assert_eq!(partial.len(), 10);

        let mut no_ax = list();
        classify_with(&mut no_ax, true, |_, _| None, |_| None);
        assert_eq!(no_ax.len(), 10);

        let mut no_spaces = list();
        classify_with(
            &mut no_spaces,
            false,
            |_, _| panic!("AX must not be read when Spaces are unknown"),
            |_| None,
        );
        assert_eq!(no_spaces.len(), 10);
    }

    #[test]
    fn closed_last_window_on_current_space_is_dropped_and_other_apps_stay() {
        let mut safari_ghost = window(30, false, "Start Page");
        safari_ghost.pid = 4001;
        safari_ghost.app_name = "Safari".into();
        safari_ghost.space_ids = Some(vec![1]);
        safari_ghost.current_space_id = Some(1);
        safari_ghost.on_current_space = Some(true);

        let mut safari_only = vec![safari_ghost.clone()];
        let mut asked = 0;
        classify_with(
            &mut safari_only,
            true,
            |pid, _| {
                assert_eq!(pid, 4001);
                asked += 1;
                Some(ax(&[], &[]))
            },
            |_| None,
        );
        assert_eq!(asked, 1);
        assert!(safari_only.is_empty());

        // Visible windows stay even if complete AX returns empty, and apps
        // without AX or without current-Space off-screen windows stay intact.
        let mut non_ax_visible = window(31, true, "Canvas");
        non_ax_visible.pid = 4002;
        let mut non_ax_ghost = window(32, false, "Closed Popup");
        non_ax_ghost.pid = 4002;
        non_ax_ghost.space_ids = Some(vec![1]);
        non_ax_ghost.on_current_space = Some(true);

        let mut unavailable_ax_offscreen = window(33, false, "Helper");
        unavailable_ax_offscreen.pid = 4003;
        unavailable_ax_offscreen.space_ids = Some(vec![1]);
        unavailable_ax_offscreen.on_current_space = Some(true);

        let mut finder_other_space = window(34, false, "Documents");
        finder_other_space.pid = 4004;
        finder_other_space.app_name = "Finder".into();
        finder_other_space.space_ids = Some(vec![2, 5]);
        finder_other_space.on_current_space = Some(false);

        let mut finder_unresolved = window(35, false, "Desktop");
        finder_unresolved.pid = 4004;
        finder_unresolved.app_name = "Finder".into();
        finder_unresolved.space_ids = Some(vec![6]);
        finder_unresolved.current_space_id = None;
        finder_unresolved.on_current_space = None;

        let mut visible_only = window(36, true, "Notes");
        visible_only.pid = 4005;

        let mut unfiltered = vec![
            safari_ghost,
            non_ax_visible,
            non_ax_ghost,
            unavailable_ax_offscreen,
            finder_other_space,
            finder_unresolved,
            visible_only,
        ];
        let mut queried_pids = Vec::new();
        classify_with(
            &mut unfiltered,
            true,
            |pid, _| {
                queried_pids.push(pid);
                match pid {
                    4001 | 4002 => Some(ax(&[], &[])),
                    4003 => None,
                    other => panic!("unexpected AX read for pid {other}"),
                }
            },
            |_| None,
        );
        queried_pids.sort_unstable();
        assert_eq!(queried_pids, [4001, 4002, 4003]);
        assert_eq!(
            kinds(&unfiltered),
            [
                (31, WindowKind::Normal),
                (33, WindowKind::Normal),
                (34, WindowKind::Normal),
                (35, WindowKind::Normal),
                (36, WindowKind::Normal),
            ]
        );
    }

    #[test]
    fn a_popup_is_passive_only_when_every_fact_proves_it() {
        use Fact::{Absent, Flag, Unknown};
        let text = |value: &str| Fact::Text(value.to_owned());
        let popup = 50187;
        let elsewhere = Some(AxWindowId::window(50172));
        let facts = [
            ("AXModal", Flag(false)),
            ("AXRole", text("AXWindow")),
            ("AXSubrole", text("AXUnknown")),
            ("AXTitle", text("")),
            ("AXMain", Flag(false)),
            ("AXFocused", Flag(false)),
            ("AXCloseButton", Absent),
        ];
        // The answer and how many attributes it took. Reads stop at the first
        // fact that does not fit.
        let judge = |changed: Option<(&str, Fact)>, focused: Option<AxWindowId>| {
            let mut reads = 0;
            let passive = is_passive_popup_with(
                popup,
                |name| {
                    assert_eq!(name, facts[reads].0);
                    reads += 1;
                    match &changed {
                        Some((other, fact)) if *other == name => fact.clone(),
                        _ => facts[reads - 1].1.clone(),
                    }
                },
                || focused,
            );
            (passive, reads)
        };
        assert_eq!(judge(None, elsewhere), (true, 7));
        for title in [text(" \t\n"), Absent] {
            assert_eq!(judge(Some(("AXTitle", title)), elsewhere), (true, 7));
        }
        // A sheet of the main window keeps focus.
        let sheet = Some(AxWindowId::sheet(60000, 50172));
        assert_eq!(judge(None, sheet), (true, 7));

        for (at, (name, _)) in facts.iter().enumerate() {
            let wrong = match *name {
                "AXRole" => text("AXSheet"),
                "AXSubrole" => text("AXStandardWindow"),
                "AXTitle" => text("Bookmark added"),
                "AXCloseButton" => Unknown,
                _ => Flag(true),
            };
            for fact in [wrong, Unknown] {
                assert_eq!(
                    judge(Some((name, fact)), elsewhere),
                    (false, at + 1),
                    "{name}"
                );
            }
        }
        for focused in [
            None,
            Some(AxWindowId::window(0)),
            Some(AxWindowId::window(popup)),
            Some(AxWindowId::sheet(60001, popup)),
            Some(AxWindowId::sheet(0, 50172)),
        ] {
            assert_eq!(judge(None, focused), (false, 7), "{focused:?}");
        }
        for (id, layer, title) in [(0, 0, ""), (popup, -1, ""), (popup, 8, ""), (popup, 0, "x")] {
            assert!(!untitled_at_normal_level(id, layer, title));
        }
    }

    #[test]
    fn only_no_value_and_unsupported_count_as_absent() {
        use bindings::*;
        assert!(is_absent_value_error(kAXErrorNoValue));
        assert!(is_absent_value_error(kAXErrorAttributeUnsupported));
        for error in [kAXErrorSuccess, kAXErrorFailure, kAXErrorCannotComplete] {
            assert!(!is_absent_value_error(error), "{error}");
        }
    }

    #[test]
    fn mark_sharing_indicators_reuses_snapshot_or_falls_back_only_when_indicator_shaped() {
        let mut ordinary = vec![window(1, true, "Main")];
        mark_sharing_indicators(
            &mut ordinary,
            Some(&[]),
            None,
            |_| panic!("must not inspect descriptions without indicator-shaped windows"),
            || panic!("must not fetch live windows without indicator-shaped windows"),
        );
        assert_eq!(kinds(&ordinary), [(1, WindowKind::Normal)]);

        let indicator = sized(window(2, true, ""), 10.0, 10.0, 66.0, 20.0);
        let raw = vec![describe(&indicator)];
        let mut with_snapshot = vec![window(1, true, "Main"), indicator.clone()];
        let mut used_snapshot = false;
        mark_sharing_indicators(
            &mut with_snapshot,
            Some(&raw),
            None,
            |descriptions| {
                used_snapshot = true;
                assert_eq!(descriptions.len(), 1);
                assert_eq!(descriptions[0].window_id, 2);
                HashSet::from([2])
            },
            || panic!("must not fetch live list when raw descriptions are provided"),
        );
        assert!(used_snapshot);
        assert_eq!(
            kinds(&with_snapshot),
            [(1, WindowKind::Normal), (2, WindowKind::SharingIndicator)]
        );

        let mut without_snapshot = vec![window(1, true, "Main"), indicator];
        let mut used_live = false;
        mark_sharing_indicators(
            &mut without_snapshot,
            None,
            None,
            |_| panic!("must not run snapshot callback when raw descriptions are absent"),
            || {
                used_live = true;
                HashSet::from([2])
            },
        );
        assert!(used_live);
        assert_eq!(
            kinds(&without_snapshot),
            [(1, WindowKind::Normal), (2, WindowKind::SharingIndicator)]
        );
    }

    #[test]
    fn mark_sharing_indicators_checks_on_screen_snapshot_before_live_fallback() {
        let mut ordinary = vec![window(1, true, "Main")];
        mark_sharing_indicators(
            &mut ordinary,
            None,
            Some(&[]),
            |_| panic!("must not inspect on-screen snapshot without indicator-shaped windows"),
            || panic!("must not fetch live list without indicator-shaped windows"),
        );
        assert_eq!(kinds(&ordinary), [(1, WindowKind::Normal)]);

        // Sole indicator-shaped window matched in on-screen snapshot: zero live calls.
        let ind_a = sized(window(2, true, ""), 10.0, 10.0, 66.0, 20.0);
        let on_screen = vec![describe(&ind_a)];
        let mut matched = vec![window(1, true, "Main"), ind_a.clone()];
        let mut inspected = false;
        mark_sharing_indicators(
            &mut matched,
            None,
            Some(&on_screen),
            |descriptions| {
                inspected = true;
                assert_eq!(descriptions.len(), 1);
                HashSet::from([2])
            },
            || panic!("must not fetch live list when every indicator-shaped window matched"),
        );
        assert!(inspected);
        assert_eq!(
            kinds(&matched),
            [(1, WindowKind::Normal), (2, WindowKind::SharingIndicator)]
        );

        // One of two indicator-shaped windows remains unmatched: falls back to live fetch.
        let ind_b = sized(window(3, true, ""), 100.0, 10.0, 66.0, 20.0);
        let mut partial = vec![window(1, true, "Main"), ind_a, ind_b];
        let mut live_calls = 0;
        mark_sharing_indicators(
            &mut partial,
            None,
            Some(&on_screen),
            |_| HashSet::from([2]),
            || {
                live_calls += 1;
                HashSet::from([3])
            },
        );
        assert_eq!(live_calls, 1);
        assert_eq!(
            kinds(&partial),
            [
                (1, WindowKind::Normal),
                (2, WindowKind::SharingIndicator),
                (3, WindowKind::SharingIndicator),
            ]
        );
    }
}
