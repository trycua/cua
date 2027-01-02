// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::*;

fn frames((x, y, w, h): (i32, i32, u32, u32), elements: Vec<Value>) -> Vec<Value> {
    let shown = ([x.into(), y.into(), w.into(), h.into()], (w, h));
    with_x11_screenshot_frames(shown, elements)
        .into_iter()
        .map(|entry| entry["screenshot_frame"].clone())
        .collect()
}

// #6935: Electron at device scale 2 on X11, its window at (1040,440)
// with a 1840x1360 native capture.
#[test]
fn dip_frames_map_onto_the_device_pixel_capture() {
    let elements = vec![
        json!({"role": "frame", "depth": 0, "frame": {"x": 520, "y": 220, "w": 920, "h": 680}}),
        json!({"role": "push button", "depth": 1, "frame": {"x": 1390, "y": 220, "w": 50, "h": 30}}),
    ];
    assert_eq!(
        frames((1040, 440, 1840, 1360), elements),
        vec![
            json!({"x": 0, "y": 0, "w": 1840, "h": 1360}),
            json!({"x": 1740, "y": 0, "w": 100, "h": 60}),
        ]
    );
}

#[test]
fn pixel_frames_keep_the_window_origin() {
    let elements = vec![
        json!({"role": "frame", "depth": 0, "frame": {"x": 520, "y": 220, "w": 920, "h": 680}}),
        json!({"role": "push button", "depth": 1, "frame": {"x": 1390, "y": 220, "w": 50, "h": 30}}),
    ];
    assert_eq!(
        frames((520, 220, 920, 680), elements),
        vec![
            json!({"x": 0, "y": 0, "w": 920, "h": 680}),
            json!({"x": 870, "y": 0, "w": 50, "h": 30}),
        ]
    );
}

#[test]
fn a_smaller_frame_elsewhere_is_not_a_device_scale() {
    // A dialog half the window's size that does not sit at half its
    // origin belongs to another window, not a scaled copy of this one.
    let elements = vec![
        json!({"role": "dialog", "depth": 0, "frame": {"x": 700, "y": 400, "w": 460, "h": 340}}),
        json!({"role": "push button", "depth": 1, "frame": {"x": 720, "y": 420, "w": 50, "h": 30}}),
    ];
    assert_eq!(
        frames((520, 220, 920, 680), elements)[1],
        json!({"x": 200, "y": 200, "w": 50, "h": 30})
    );
}

#[test]
fn only_the_window_s_own_frame_shows_a_device_scale() {
    // The window's frame matches its X11 rectangle; a half-size dialog
    // at its origin is not this window's frame in DIPs.
    let elements = vec![
        json!({"role": "frame", "depth": 0, "frame": {"x": 0, "y": 0, "w": 1920, "h": 1080}}),
        json!({"role": "dialog", "depth": 1, "frame": {"x": 0, "y": 0, "w": 960, "h": 540}}),
    ];
    assert_eq!(
        frames((0, 0, 1920, 1080), elements.clone())[0],
        json!({"x": 0, "y": 0, "w": 1920, "h": 1080})
    );
    // Element order does not pick the window frame.
    let other_window_first = elements.into_iter().rev().collect();
    assert_eq!(
        frames((0, 0, 1920, 1080), other_window_first)[1],
        json!({"x": 0, "y": 0, "w": 1920, "h": 1080})
    );
}

#[test]
fn a_nested_dialog_is_not_a_window_frame() {
    let elements = vec![
        json!({"role": "frame", "depth": 0, "frame": {"x": 0, "y": 0, "w": 1280, "h": 720}}),
        json!({"role": "dialog", "depth": 1, "frame": {"x": 0, "y": 0, "w": 1920, "h": 1080}}),
    ];
    assert_eq!(
        frames((0, 0, 2560, 1440), elements)[0],
        json!({"x": 0, "y": 0, "w": 2560, "h": 1440})
    );
}

#[test]
fn the_dip_root_spans_the_capture_despite_rounding() {
    let elements = vec![
        json!({"role": "frame", "depth": 0, "frame": {"x": 520, "y": 220, "w": 920, "h": 680}}),
    ];
    assert_eq!(
        frames((1040, 440, 1840, 1361), elements)[0],
        json!({"x": 0, "y": 0, "w": 1840, "h": 1361})
    );
}

#[test]
fn an_odd_dip_width_still_fits_a_far_origin() {
    // 801 pixels are 400.5 DIPs, reported as 401.
    let elements = vec![
        json!({"role": "frame", "depth": 0, "frame": {"x": 960, "y": 220, "w": 401, "h": 300}}),
    ];
    assert_eq!(
        frames((1920, 440, 801, 600), elements)[0],
        json!({"x": 0, "y": 0, "w": 801, "h": 600})
    );
}

#[test]
fn the_closest_dip_frame_is_the_window_s() {
    let elements = vec![
        json!({"role": "frame", "depth": 0, "frame": {"x": 961, "y": 220, "w": 401, "h": 300}}),
        json!({"role": "frame", "depth": 0, "frame": {"x": 960, "y": 220, "w": 400, "h": 300}}),
    ];
    assert_eq!(
        frames((1920, 440, 800, 600), elements)[1],
        json!({"x": 0, "y": 0, "w": 800, "h": 600})
    );
}

#[test]
fn identical_window_frames_both_span_the_capture() {
    // Two maximized windows on an odd-height work area: 1055 pixels are
    // 527.5 DIPs, reported as 528.
    let root = json!({"x": 0, "y": 0, "w": 960, "h": 528});
    let elements = vec![
        json!({"role": "frame", "depth": 0, "frame": root}),
        json!({"role": "frame", "depth": 0, "frame": root}),
    ];
    let capture = json!({"x": 0, "y": 0, "w": 1920, "h": 1055});
    assert_eq!(
        frames((0, 0, 1920, 1055), elements),
        vec![capture.clone(), capture]
    );
}

#[test]
fn an_application_wide_tree_finds_the_scaled_window_frame() {
    // Two DPR-2 windows: the walk could not scope DIP extents to the
    // X11 window, so it offers both frames.
    let elements = vec![
        json!({"role": "frame", "depth": 0, "frame": {"x": 0, "y": 0, "w": 400, "h": 300}}),
        json!({"role": "frame", "depth": 0, "frame": {"x": 520, "y": 220, "w": 920, "h": 680}}),
    ];
    assert_eq!(
        frames((1040, 440, 1840, 1360), elements)[1],
        json!({"x": 0, "y": 0, "w": 1840, "h": 1360})
    );
}

#[test]
fn an_odd_pixel_origin_maps_the_frame_to_the_capture_origin() {
    let elements = vec![
        json!({"role": "frame", "depth": 0, "frame": {"x": 520, "y": 220, "w": 920, "h": 680}}),
    ];
    assert_eq!(
        frames((1041, 441, 1840, 1360), elements)[0],
        json!({"x": 0, "y": 0, "w": 1840, "h": 1360})
    );
}

#[test]
fn rows_gain_centre_and_size_from_screenshot_frames() {
    let md =
        "- [0] frame \"A\"\n  - [1] push button \"Share\" [actions=[\"click\"]]\n  - label \"x\"\n";
    let elements = vec![
        json!({"element_index": 1, "screenshot_frame": {"x": 100, "y": 40, "w": 60, "h": 20}}),
        json!({"element_index": 7}),
    ];
    let out = annotate_markdown_with_frames(md, &elements, &[]).unwrap();
    assert!(
        out.contains("[1] push button \"Share\" [actions=[\"click\"]] @(130,50) 60x20\n"),
        "{out}"
    );
    assert!(out.contains("- [0] frame \"A\"\n"), "{out}");
    assert!(out.contains("  - label \"x\"\n"), "{out}");
}

#[test]
fn display_rows_take_frames_in_walk_order_when_counts_agree() {
    let md = "- frame = \"W\"\n  - label = \"Hover here\"\n    - [0] push button \"Go\"\n";
    let display = vec![None, Some([10, 20, 100, 30])];
    let out = annotate_markdown_with_frames(md, &[], &display).unwrap();
    assert!(
        out.contains("label = \"Hover here\" @(60,35) 100x30\n"),
        "{out}"
    );
    assert!(out.contains("- frame = \"W\"\n"), "{out}");
    // A filtered read has fewer rows than the walk: nothing is guessed.
    assert_eq!(
        annotate_markdown_with_frames("  - label = \"x\"\n", &[], &display),
        None
    );
}

#[test]
fn no_frames_leaves_the_tree_unchanged() {
    assert_eq!(
        annotate_markdown_with_frames("- [1] a\n", &[json!({"element_index": 1})], &[]),
        None
    );
}

#[test]
fn framed_elements_lead_and_keep_their_relative_order() {
    let elements = vec![
        json!({"element_index": 0, "role": "menu"}),
        json!({"element_index": 1, "role": "push button", "frame": {"x": 1, "y": 1, "w": 2, "h": 2}}),
        json!({"element_index": 2, "role": "menu"}),
        json!({"element_index": 3, "role": "paragraph", "frame": {"x": 1, "y": 9, "w": 2, "h": 2}}),
    ];
    let ordered: Vec<u64> = framed_elements_first(elements)
        .iter()
        .map(|e| e["element_index"].as_u64().unwrap())
        .collect();
    assert_eq!(ordered, vec![1, 3, 0, 2]);
}

#[test]
fn a_frameless_popup_returns_only_the_menu_entries_drawn_inside_it() {
    let elements = vec![
        json!({"element_index": 1, "role": "push button", "frame": {"x": 5, "y": 5, "w": 20, "h": 20}}),
        json!({"element_index": 2, "role": "menu item", "label": "Paragraph...", "frame": {"x": 2, "y": 30, "w": 180, "h": 22}}),
        json!({"element_index": 3, "role": "menu item", "label": "elsewhere", "frame": {"x": 400, "y": 30, "w": 180, "h": 22}}),
        json!({"element_index": 4, "role": "menu", "label": "Format"}),
    ];
    let kept: Vec<u64> = popup_menu_elements(elements.clone(), [0., 0., 200., 400.])
        .iter()
        .map(|e| e["element_index"].as_u64().unwrap())
        .collect();
    assert_eq!(kept, vec![2]);
    assert_eq!(
        popup_menu_elements(elements[..1].to_vec(), [0., 0., 200., 400.]).len(),
        1
    );
}

#[test]
fn a_combo_popup_returns_the_rows_of_the_list_that_fills_it() {
    // Qt: the combo list lives under the combo box inside the dialog; the
    // main window's menubar entries are elsewhere on the screen.
    let elements = vec![
        json!({"element_index": 1, "role": "menu", "label": "Audio", "frame": {"x": -600, "y": -300, "w": 50, "h": 20}}),
        json!({"element_index": 7, "role": "list", "frame": {"x": 1, "y": 1, "w": 198, "h": 118}}),
        json!({"element_index": 8, "role": "list item", "label": "Desktop", "parent_index": 7, "frame": {"x": 2, "y": 2, "w": 190, "h": 22}}),
        json!({"element_index": 9, "role": "list item", "label": "user", "parent_index": 7, "frame": {"x": 2, "y": 26, "w": 190, "h": 22}}),
        json!({"element_index": 12, "role": "push button", "label": "Open", "frame": {"x": 20, "y": 20, "w": 60, "h": 20}}),
    ];
    let kept: Vec<u64> = popup_menu_elements(elements, [0., 0., 200., 120.])
        .iter()
        .map(|e| e["element_index"].as_u64().unwrap())
        .collect();
    assert_eq!(kept, vec![8, 9]);
}

#[test]
fn a_list_popup_without_an_indexed_container_keeps_its_item_rows_only() {
    let elements = vec![
        json!({"element_index": 1, "role": "menu", "label": "Audio", "frame": {"x": 1, "y": 1, "w": 50, "h": 20}}),
        json!({"element_index": 8, "role": "list item", "label": "Desktop", "frame": {"x": 2, "y": 2, "w": 190, "h": 22}}),
        json!({"element_index": 9, "role": "tree item", "label": "user", "frame": {"x": 2, "y": 26, "w": 190, "h": 22}}),
        json!({"element_index": 12, "role": "push button", "label": "Open", "frame": {"x": 20, "y": 20, "w": 60, "h": 20}}),
    ];
    let kept: Vec<u64> = popup_menu_elements(elements, [0., 0., 200., 120.])
        .iter()
        .map(|e| e["element_index"].as_u64().unwrap())
        .collect();
    assert_eq!(kept, vec![8, 9]);
}
