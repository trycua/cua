// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::*;
use crate::ax::exact_target::AxWindowId;

fn at(x: f64, y: f64, width: f64, height: f64) -> WindowBounds {
    WindowBounds {
        x,
        y,
        width,
        height,
    }
}

/// An ordinary visible window over the point (50, 50).
fn window(window_id: u32, pid: i32) -> WindowDescription {
    WindowDescription {
        window_id,
        pid,
        app_name: format!("App {pid}"),
        title: String::new(),
        bounds: at(0.0, 0.0, 100.0, 100.0),
        layer: 0,
        is_on_screen: true,
        alpha: 1.0,
    }
}

fn info(window_id: u32, pid: i32) -> WindowInfo {
    window_info_from_description(window(window_id, pid))
}

const OWN_PID: i32 = 999;
const TARGET: u32 = 1;

/// What covers `TARGET` at (50, 50) when hits land on `hits`, front to back.
fn cover(windows: &[WindowDescription], hits: &[u32]) -> Cover {
    let mut hits = hits.iter().copied();
    covering_in(
        windows,
        TARGET,
        (50.0, 50.0),
        OWN_PID,
        || None,
        |_| hits.next(),
    )
}

fn covered_by(pid: u32, id: u64) -> Cover {
    Cover::Covered(Window { pid, id })
}

#[test]
fn a_target_that_is_gone_hidden_or_elsewhere_is_never_reported_clear() {
    let target = window(TARGET, 10);
    assert_eq!(cover(&[window(2, 20)], &[]), Cover::TargetMissing);
    let hidden = WindowDescription {
        is_on_screen: false,
        ..target.clone()
    };
    assert_eq!(cover(&[hidden], &[]), Cover::TargetMissing);
    for point in [(100.0, 50.0), (-1.0, 50.0), (f64::NAN, 50.0)] {
        let windows = std::slice::from_ref(&target);
        let seen = covering_in(windows, TARGET, point, OWN_PID, || None, |_| None);
        assert_eq!(seen, Cover::PointOutsideTarget);
    }
}

#[test]
fn only_visible_windows_of_others_in_front_can_cover() {
    let clear = [
        window(2, OWN_PID),
        WindowDescription {
            alpha: 0.0,
            ..window(3, 20)
        },
        WindowDescription {
            is_on_screen: false,
            ..window(4, 20)
        },
        WindowDescription {
            bounds: at(60.0, 60.0, 10.0, 10.0),
            ..window(5, 20)
        },
        window(TARGET, 10),
        window(6, 20),
    ];
    // No hit test runs: geometry alone settles it.
    let seen = covering_in(
        &clear,
        TARGET,
        (50.0, 50.0),
        OWN_PID,
        || panic!("no hit test needed"),
        |_| panic!("no hit test needed"),
    );
    assert_eq!(seen, Cover::Uncovered);
}

#[test]
fn a_window_on_any_layer_covers_unless_the_hit_test_shows_clicks_pass_through_it() {
    for layer in [0, 3, 25, 101] {
        let front = WindowDescription {
            layer,
            ..window(2, 20)
        };
        let windows = [front, window(TARGET, 10)];
        assert_eq!(cover(&windows, &[2]), covered_by(20, 2));
        assert_eq!(cover(&windows, &[TARGET]), Cover::Uncovered);
        // Unanswered, or answered with a window the list does not hold.
        assert_eq!(cover(&windows, &[]), covered_by(20, 2));
        assert_eq!(cover(&windows, &[77]), covered_by(20, 2));
    }
    // The dimmer in front lets clicks through to the alert behind it.
    let windows = [window(3, 30), window(2, 20), window(TARGET, 10)];
    assert_eq!(cover(&windows, &[2]), covered_by(20, 2));
    // The driver's own overlay is stepped over.
    let windows = [window(4, OWN_PID), window(2, 20), window(TARGET, 10)];
    assert_eq!(cover(&windows, &[4, TARGET]), Cover::Uncovered);
    assert_eq!(cover(&windows, &[4, 2]), covered_by(20, 2));
}

#[test]
fn the_appkit_hit_test_wins_where_it_can_run() {
    let windows = [window(2, 20), window(TARGET, 10)];
    let ask = |hit: Option<WindowDescription>| {
        let skylight = |_| panic!("AppKit answered");
        let point = (50.0, 50.0);
        covering_in(&windows, TARGET, point, OWN_PID, || Some(hit), skylight)
    };
    assert_eq!(ask(Some(windows[1].clone())), Cover::Uncovered);
    assert_eq!(ask(Some(windows[0].clone())), covered_by(20, 2));
    assert_eq!(ask(None), covered_by(20, 2), "unconfirmed fails closed");
}

#[test]
fn only_an_untitled_or_raised_surface_of_the_same_app_is_a_popup() {
    let popup = window(2, 10);
    assert!(popup_candidate_at(&popup, 10, 50.0, 50.0));
    assert!(!popup_candidate_at(&popup, 11, 50.0, 50.0));
    assert!(!popup_candidate_at(&popup, 10, 150.0, 50.0));
    let sibling = WindowDescription {
        title: "Document 2".into(),
        ..popup.clone()
    };
    assert!(!popup_candidate_at(&sibling, 10, 50.0, 50.0));
    let menu = WindowDescription {
        layer: MENU_WINDOW_LAYER,
        ..sibling.clone()
    };
    assert!(popup_candidate_at(&menu, 10, 50.0, 50.0));

    let over = |windows: &[WindowDescription]| {
        same_app_surface_over_in(windows, 10, TARGET, 50.0, 50.0).map(|window| window.window_id)
    };
    assert_eq!(over(&[sibling, window(TARGET, 10)]), None);
    assert_eq!(over(&[window(TARGET, 10), popup.clone()]), None, "behind");
    assert_eq!(over(&[popup]), None, "no target");
}

#[test]
fn an_exact_window_belongs_to_one_pid_or_names_its_owner() {
    let mine = owned(Some(window(7, 10)), 10, |_| Some(false)).unwrap();
    assert_eq!(mine.description.window_id, 7);
    assert_eq!(mine.on_current_space, Some(false));
    let no_space = |_: &WindowDescription| panic!("a foreign window's Space is not read");
    assert_eq!(
        owned(Some(window(7, 20)), 10, no_space),
        Err(WindowOwner::ForeignPid {
            owner_pid: 20,
            owner_app_name: "App 20".into()
        })
    );
    assert_eq!(owned(None, 10, no_space), Err(WindowOwner::Unknown));

    assert_eq!(window_on_current_space(Some(&[4, 5]), Some(5)), Some(true));
    assert_eq!(window_on_current_space(Some(&[4]), Some(5)), Some(false));
    assert_eq!(window_on_current_space(None, Some(5)), None);
    assert_eq!(window_on_current_space(Some(&[4]), None), None);
}

#[test]
fn listings_show_real_modal_panels_but_not_the_systems_invisible_helpers() {
    let modal = WindowDescription {
        layer: MODAL_PANEL_LAYER,
        ..window(2, 20)
    };
    let helper = WindowDescription {
        bounds: at(0.0, 0.0, 4.0, 4.0),
        ..modal.clone()
    };
    let transparent = WindowDescription {
        alpha: 0.0,
        ..modal.clone()
    };
    let palette = WindowDescription {
        layer: 3,
        ..modal.clone()
    };
    let admitted = |filter: LayerFilter| {
        [&window(1, 20), &modal, &helper, &transparent, &palette].map(|w| filter.admits(w))
    };
    let listed = LayerFilter::ZeroAndModalPanels;
    assert_eq!(admitted(listed), [true, true, false, false, false]);
    let zero = LayerFilter::ZeroOnly;
    assert_eq!(admitted(zero), [true, false, false, false, false]);
    assert_eq!(admitted(LayerFilter::AnyLayer), [true; 5]);
}

#[test]
fn z_indices_follow_the_live_order_and_stay_contiguous_after_a_filter() {
    let mut windows = [info(1, 10), info(2, 10), info(3, 10), info(4, 10)];
    apply_live_z_order(&mut windows, &[3, 1, 2]);
    let order = |windows: &[WindowInfo]| windows.iter().map(|w| w.z_index).collect::<Vec<_>>();
    assert_eq!(order(&windows), [Some(1), Some(0), Some(2), None]);
    let mut kept = vec![windows[1].clone(), windows[3].clone(), windows[2].clone()];
    normalize_z_indices(&mut kept);
    assert_eq!(order(&kept), [Some(0), None, Some(1)]);
}

#[test]
fn the_main_window_is_the_frontmost_visible_one_else_the_largest() {
    let mut windows = vec![info(1, 10), info(2, 10), info(3, 10)];
    apply_live_z_order(&mut windows, &[2, 1]);
    windows[2].is_on_screen = false;
    windows[2].bounds.width = 900.0;
    assert_eq!(main_window_in(&windows), Some(2));
    for window in &mut windows {
        window.is_on_screen = false;
    }
    assert_eq!(main_window_in(&windows), Some(3));
    assert_eq!(main_window_in(&[]), None);

    windows[0].layer = 3;
    prefer_layer0(&mut windows);
    assert_eq!(
        windows.iter().map(|w| w.window_id).collect::<Vec<_>>(),
        [2, 3]
    );
    windows.iter_mut().for_each(|w| w.layer = 25);
    prefer_layer0(&mut windows);
    assert_eq!(windows.len(), 2, "kept when there is no ordinary window");

    let palette = WindowDescription {
        layer: 3,
        ..window(5, 10)
    };
    let list = [palette, window(6, 20), window(7, 10), window(8, 10)];
    assert_eq!(frontmost_visible_layer0_window_id(&list, 10), Some(7));
    assert_eq!(frontmost_visible_layer0_window_id(&list, 30), None);
}

#[test]
fn a_sharing_indicator_is_small_and_holds_a_theme_widget() {
    const SERVICE: i32 = 77;
    let indicator = WindowDescription {
        bounds: at(10.0, 10.0, 66.0, 20.0),
        ..window(1, 10)
    };
    let widget = WindowDescription {
        bounds: at(20.0, 12.0, 14.0, 14.0),
        ..window(2, SERVICE)
    };
    let found = |windows: &[WindowDescription]| {
        let ids = sharing_indicators_in(windows, |pid| pid == SERVICE);
        ids.into_iter().collect::<Vec<_>>()
    };
    assert_eq!(found(&[indicator.clone(), widget.clone()]), [1]);
    assert!(found(std::slice::from_ref(&indicator)).is_empty());
    let other_app = WindowDescription {
        pid: 20,
        ..widget.clone()
    };
    assert!(found(&[indicator, other_app]).is_empty());
    assert!(found(&[window(3, 10), widget]).is_empty(), "full-size host");
}

#[test]
fn panel_keys_go_to_the_one_service_that_shadows_the_focused_sheet() {
    const SERVICE: i32 = 77;
    let is_service = |pid: i32| pid >= SERVICE;
    let recipient = |windows: &[WindowInfo]| panel_key_recipient_in(windows, 10, 1, is_service);
    assert_eq!(recipient(&[info(1, 10), info(2, SERVICE)]), Some(SERVICE));
    assert_eq!(recipient(&[info(1, 10), info(2, 20)]), None);
    assert_eq!(recipient(&[info(1, 20), info(2, SERVICE)]), None);
    let two = [info(1, 10), info(2, SERVICE), info(3, SERVICE + 1)];
    assert_eq!(recipient(&two), None, "ambiguous");

    let host = window(1, 10);
    let shadow = window(2, SERVICE);
    let both = [host.clone(), shadow.clone()];
    assert!(is_open_save_panel_in(&both, &host, is_service));
    assert!(is_open_save_panel_in(&[], &shadow, is_service));
    assert!(!is_open_save_panel_in(&both[..1], &host, is_service));
    assert!(path_is_open_save_panel_service(
        "/System/Library/Frameworks/AppKit.framework/Versions/C/XPCServices/\
         com.apple.appkit.xpc.openAndSavePanelService.xpc/Contents/MacOS/x"
    ));
    assert!(!path_is_open_save_panel_service(
        "/tmp/com.apple.appkit.xpc.openAndSavePanelService.xpc/x"
    ));

    let sheet = AxWindowId::sheet(5, 1);
    assert_eq!(panel_sheet(sheet, Some(1), true), Some(5));
    assert_eq!(panel_sheet(sheet, Some(9), true), None);
    let plain = AxWindowId::window(1);
    assert_eq!(panel_sheet(plain, Some(1), true), None);
    assert_eq!(panel_sheet(plain, None, false), Some(1));
}

#[test]
fn menus_are_counted_only_when_the_window_list_was_read() {
    let menu = WindowDescription {
        layer: MENU_WINDOW_LAYER,
        ..window(3, 10)
    };
    let windows = [menu, window(1, 10), window(2, 20)];
    assert_eq!(menu_window_ids_in(&windows, 10), Some(vec![3]));
    assert_eq!(menu_window_ids_in(&windows, 20), Some(vec![]));
    assert_eq!(menu_window_ids_in(&[], 10), None);

    let mut open = [Some(2), Some(1), Some(0)].into_iter();
    let limit = Duration::from_secs(10);
    let closed = poll_until_no_menu(|| open.next().expect("stops at zero"), limit);
    assert_eq!(closed, Some(true));
    let still_open = poll_until_no_menu(|| Some(1), Duration::ZERO);
    assert_eq!(still_open, Some(false));
    assert_eq!(poll_until_no_menu(|| None, limit), None);
}

#[test]
fn a_calls_window_reads_are_shared_until_the_desktop_changes() {
    let mut list = OnScreenWindows::default();
    assert_eq!(list.get_or_capture_with(|| vec![window(1, 10)]).len(), 1);
    list.get_or_capture_with(|| panic!("one read serves the whole call"));

    let mut list = OnScreenWindows::from_captured(vec![window(1, 10)], (3, 7));
    list.clear_if_stale((3, 7));
    assert!(list.as_deref().is_some());
    list.clear_if_stale((3, 8));
    assert!(list.as_deref().is_none());

    let mut call = ActionWindowSnapshot::default();
    call.seed_window_description(window(1, 10));
    let desktop_level = WindowDescription {
        layer: -20,
        ..window(3, 20)
    };
    let listed = vec![window(2, 10), desktop_level];
    call.seed_on_screen(OnScreenWindows::from_captured(listed, (0, 0)));
    let known = |call: &ActionWindowSnapshot| {
        [1, 2, 3].map(|id| call.cached_window_description(id).is_some())
    };
    assert_eq!(known(&call), [true, true, false]);
    call.clear_focus_after_scope_mutation();
    assert_eq!(
        known(&call),
        [true, false, false],
        "geometry outlives focus"
    );
    call.invalidate_after_mutation();
    assert_eq!(known(&call), [false; 3]);
}

#[test]
fn a_focused_element_read_holds_only_under_the_same_observer_and_epochs() {
    let stamp = FocusedElementStamp {
        pid: 10,
        observer_generation: 2,
        epoch: 5,
        focus_epoch: 9,
    };
    assert!(stamp.matches(10, true, 5, Some((2, 9))));
    assert!(!stamp.matches(11, true, 5, Some((2, 9))));
    assert!(!stamp.matches(-1, true, 5, Some((2, 9))));
    assert!(!stamp.matches(10, false, 5, Some((2, 9))));
    assert!(!stamp.matches(10, true, 6, Some((2, 9))));
    for observer in [None, Some((3, 9)), Some((2, 10))] {
        assert!(!stamp.matches(10, true, 5, observer));
    }
}

/// Some apps cut a title through the middle of an emoji, which is no valid
/// UTF-16; such a window must still be listed.
#[test]
fn a_description_survives_missing_odd_and_broken_values() {
    use core_foundation::base::{CFType, TCFType};
    use core_foundation::string::{CFString, CFStringRef};
    use core_foundation::{boolean::CFBoolean, dictionary::CFDictionary, number::CFNumber};
    extern "C" {
        fn CFStringCreateWithCharacters(
            allocator: *const std::ffi::c_void,
            characters: *const u16,
            length: isize,
        ) -> CFStringRef;
    }
    let half_emoji = [u16::from(b'A'), 0xD83D];
    let title = unsafe {
        let title = CFStringCreateWithCharacters(std::ptr::null(), half_emoji.as_ptr(), 2);
        CFString::wrap_under_create_rule(title)
    };
    let parse = |pairs: &[(&'static str, CFType)]| {
        let pairs: Vec<_> = pairs
            .iter()
            .map(|(key, value)| (CFString::from_static_string(key), value.clone()))
            .collect();
        let dict = CFDictionary::from_CFType_pairs(&pairs);
        parse_description(dict.as_CFTypeRef()).unwrap()
    };
    let bounds = CFDictionary::from_CFType_pairs(&[
        (CFString::from("X"), CFNumber::from(-20.0)),
        (CFString::from("Y"), CFNumber::from(f64::NAN)),
        (CFString::from("Width"), CFNumber::from(300.5)),
    ]);
    let read = parse(&[
        ("kCGWindowNumber", CFNumber::from(41).as_CFType()),
        ("kCGWindowOwnerPID", CFNumber::from(10).as_CFType()),
        ("kCGWindowOwnerName", CFNumber::from(3).as_CFType()),
        ("kCGWindowName", title.as_CFType()),
        ("kCGWindowIsOnscreen", CFBoolean::true_value().as_CFType()),
        ("kCGWindowBounds", bounds.as_CFType()),
    ]);
    assert_eq!((read.window_id, read.pid), (41, 10));
    assert!(read.title.starts_with('A') && read.app_name.is_empty());
    assert!(read.is_on_screen);
    assert_eq!(read.bounds, at(-20.0, 0.0, 300.5, 0.0));
    let empty = parse(&[]);
    assert_eq!((empty.window_id, empty.is_on_screen), (0, false));
    let number = CFNumber::from(1);
    assert!(parse_description(number.as_CFTypeRef()).is_none());
}
