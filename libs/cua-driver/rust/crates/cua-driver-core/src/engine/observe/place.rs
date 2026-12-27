// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Where the rows of a tree are in the image that was delivered with it.

use crate::{
    accessibility::Projection,
    element_frame::with_screenshot_frames,
    os_backend::{NativeFacts, TreeSource, WindowFacts},
};
use serde_json::{json, Value};
use std::collections::HashMap;

/// A rectangle of the screen as `[x, y, width, height]`, and the size of the
/// image that shows it.
pub(super) type Shown = ([f64; 4], (u32, u32));

/// Image pixels per unit of the screen. A one-pixel side can only be scaled
/// along the other.
fn image_scale(([_, _, w, h], delivered): Shown) -> f64 {
    let ratio = |shown: f64, full: f64| (full > 0.0).then(|| shown / full);
    let across = ratio(f64::from(delivered.0), w).filter(|scale| *scale != 1.0);
    let down = || ratio(f64::from(delivered.1), h);
    across.or_else(down).unwrap_or(1.0)
}

/// Give each row that has a frame its rectangle in the image. AT-SPI rows are
/// also ordered and narrowed to the window; `true` when the text tree then
/// names where its rows are.
pub(crate) fn rows(
    rows: &mut Projection<'_>,
    markdown: &mut String,
    source: &mut TreeSource,
    shown: Option<Shown>,
    facts: Option<&WindowFacts>,
) -> bool {
    let elements = std::mem::take(&mut rows.elements);
    let TreeSource::Process(source) = source else {
        rows.elements = match shown {
            Some(shown) => {
                let ([x, y, ..], _) = shown;
                with_screenshot_frames(elements, (x, y), image_scale(shown))
            }
            None => elements,
        };
        return false;
    };
    let popup = facts
        .filter(|facts| matches!(facts.native, NativeFacts::Linux { popup: true, .. }))
        .and_then(|facts| facts.frame.as_ref())
        .map(|frame| frame.sides());
    let mut elements = framed_elements_first(elements);
    let window = shown.filter(|_| popup.is_none());
    if let Some(shown) = shown {
        let ([x, y, ..], _) = shown;
        elements = match window {
            Some(window) => with_x11_screenshot_frames(window, elements),
            None => with_screenshot_frames(elements, (x, y), image_scale(shown)),
        };
    }
    // A popup that has no AT-SPI frame of its own (LibreOffice VCL menus live
    // under the menubar's `menu` node): return the open menu's items, the ones
    // drawn inside the popup, instead of the whole application.
    if let Some(popup) = popup.filter(|_| !source.window_scoped) {
        elements = popup_menu_elements(elements, popup);
    }
    // Labels, hot zones and icons have no element, and their frames use the
    // same origin and scale, unless the toolkit reports DIPs. A filtered tree
    // does not list them all.
    let observations = std::mem::take(&mut source.observations);
    let placed = window.filter(|(window, _)| {
        !rows.is_filtered() && dip_window_frame(*window, &elements).is_none()
    });
    let display: Vec<_> = match placed {
        Some(shown) => {
            let ([x, y, ..], _) = shown;
            let scale = image_scale(shown);
            let pixels = |side: f64| (side * scale).round() as i64;
            let frame = |f: &cua_driver_contract::ElementFrame| {
                [pixels(f.x - x), pixels(f.y - y), pixels(f.w), pixels(f.h)]
            };
            let frames = observations.iter().map(|row| row.frame.as_ref().map(frame));
            frames.collect()
        }
        None => Vec::new(),
    };
    // A text-only model aims a hover or a click from the row alone.
    let annotated = annotate_markdown_with_frames(markdown, &elements, &display);
    rows.elements = elements;
    if !source.trusted {
        rows.observations = None;
    }
    if let Some(own) = &mut rows.observations {
        *own = observations;
    }
    let named = annotated.is_some();
    if let Some(annotated) = annotated {
        *markdown = annotated;
    }
    named
}

/// Elements that have a frame (visible, hit-testable on the screenshot)
/// come first, in walk order; frameless ones follow. A client that caps the
/// result then still shows the document, toolbar and sidebar controls.
fn framed_elements_first(elements: Vec<Value>) -> Vec<Value> {
    let (framed, frameless): (Vec<_>, Vec<_>) = elements
        .into_iter()
        .partition(|entry| entry.get("frame").is_some());
    framed.into_iter().chain(frameless).collect()
}

/// Roles a popup's rows carry: menu entries, and the list / tree / table
/// rows of a combo list, a completer or a chooser popover.
fn popup_item_role(role: &str) -> bool {
    let role = role.trim().to_ascii_lowercase();
    role.contains("menu item")
        || role == "menu"
        || role.contains("list item")
        || role.contains("tree item")
        || role.contains("table cell")
        || role == "cell"
        || role == "item"
        || role == "option"
}

/// The entries drawn inside a `popup`. When an indexed container (Qt exposes
/// the combo list under the combo box inside the dialog) fills the popup, its
/// subtree is the popup's content; otherwise the item-role elements inside the
/// box. Falls back to the input when nothing matches, so a popup that is not a
/// menu (a GTK popover without its own frame) still returns what the walk
/// found.
fn popup_menu_elements(elements: Vec<Value>, popup: [f64; 4]) -> Vec<Value> {
    const EDGE: f64 = 2.0;
    let [px, py, pw, ph] = popup;
    let inside = |entry: &Value| {
        sides(&entry["frame"]).is_some_and(|[x, y, w, h]| {
            let (x, y) = (x - px, y - py);
            x >= -EDGE && y >= -EDGE && x + w <= pw + EDGE && y + h <= ph + EDGE
        })
    };
    let role = |entry: &Value| entry["role"].as_str().unwrap_or("").to_ascii_lowercase();
    let index = |entry: &Value| entry["element_index"].as_u64();
    let area = |entry: &Value| sides(&entry["frame"]).map_or(0.0, |[_, _, w, h]| w * h);
    // The list behind a combo box or completer, the menu behind a context menu.
    let holds_items = |entry: &Value| {
        matches!(
            role(entry).as_str(),
            "list"
                | "list box"
                | "menu"
                | "tree"
                | "tree table"
                | "table"
                | "panel"
                | "scroll pane"
                | "filler"
        )
    };
    let fills = |entry: &Value| pw * ph > 0.0 && area(entry) >= pw * ph * 0.6;
    let container = elements
        .iter()
        .filter(|entry| inside(entry) && holds_items(entry) && fills(entry))
        .max_by(|a, b| area(a).total_cmp(&area(b)))
        .and_then(index);
    let items: Vec<&Value> = elements
        .iter()
        .filter(|entry| popup_item_role(&role(entry)) && inside(entry))
        .collect();
    let subtree = container.map_or_else(Vec::new, |container| {
        let parents: HashMap<u64, u64> = elements
            .iter()
            .filter_map(|entry| Some((index(entry)?, entry["parent_index"].as_u64()?)))
            .collect();
        let descends = |from: u64| {
            let up = std::iter::successors(Some(from), |at| parents.get(at).copied());
            up.skip(1).take(64).any(|above| above == container)
        };
        let below = |entry: &&Value| index(entry).is_some_and(|i| i != container && descends(i));
        elements.iter().filter(below).collect()
    });
    // A popup is either a menu or a list: when list / tree / table rows are
    // drawn inside it, menubar entries whose extents happen to fit the box
    // (Qt reports the main window's menubar items inside a chooser popup's
    // rectangle) are not its content.
    let of_list = |entry: &&Value| !role(entry).contains("menu");
    let rows: Vec<_> = items.iter().copied().filter(of_list).collect();
    let shown = [subtree, rows, items]
        .into_iter()
        .find(|set| !set.is_empty());
    match shown.map(|set| set.into_iter().cloned().collect()) {
        Some(shown) => shown,
        None => elements,
    }
}

/// The `[x, y, w, h]` of a published frame.
fn sides(frame: &Value) -> Option<[f64; 4]> {
    let [x, y, w, h] = ["x", "y", "w", "h"].map(|side| frame[side].as_f64());
    Some([x?, y?, w?, h?])
}

/// Add `screenshot_frame` to the elements of an X11 window, whose frames can
/// be in DIPs.
fn with_x11_screenshot_frames(shown: Shown, elements: Vec<Value>) -> Vec<Value> {
    let (window, (width, height)) = shown;
    let captured = image_scale(shown);
    let Some((root, origin, scale)) = dip_window_frame(window, &elements) else {
        return with_screenshot_frames(elements, (window[0], window[1]), captured);
    };
    let root = elements[root]["frame"].clone();
    let mut elements = with_screenshot_frames(elements, origin, scale * captured);
    // The root is the whole capture; its DIP size was rounded. Any element
    // with the root's bounds, such as a second maximized window, covers the
    // same pixels.
    for entry in elements.iter_mut().filter(|entry| entry["frame"] == root) {
        entry["screenshot_frame"] = json!({"x": 0, "y": 0, "w": width, "h": height});
    }
    elements
}

/// The window's top-level frame when its frames are in DIPs: its position in
/// `elements`, its origin, and the X11 pixels per DIP. Chromium under a device
/// scale reports AT-SPI extents in DIPs while its X11 window is in device
/// pixels, so its frame is the X11 window rectangle divided by that scale.
/// Only the shallowest top-level frames are windows; an application-wide tree
/// holds several, and one that matches the window in pixels means no scale.
fn dip_window_frame(window: [f64; 4], elements: &[Value]) -> Option<(usize, (f64, f64), f64)> {
    let top_level_depth = |entry: &Value| {
        let role = entry["role"].as_str()?.to_ascii_lowercase();
        let top_level = matches!(role.as_str(), "frame" | "window" | "dialog");
        (top_level && entry.get("frame").is_some())
            .then(|| entry["depth"].as_u64())
            .flatten()
    };
    let depth = elements.iter().filter_map(top_level_depth).min()?;
    let fits: Vec<(usize, [f64; 4], f64)> = elements
        .iter()
        .enumerate()
        .filter(|(_, entry)| top_level_depth(entry) == Some(depth))
        .filter_map(|(index, entry)| {
            let frame = sides(&entry["frame"])?;
            Some((index, frame, fitting_scale(frame, window)?))
        })
        .collect();
    if fits.iter().any(|(_, _, scale)| *scale == 1.0) {
        return None;
    }
    // Of several DIP frames, the one closest to the window is its own.
    let miss = |frame: &[f64; 4], scale: f64| -> f64 {
        frame
            .iter()
            .zip(window)
            .map(|(f, w)| (f * scale - w).abs())
            .sum()
    };
    fits.into_iter()
        .min_by(|a, b| miss(&a.1, a.2).total_cmp(&miss(&b.1, b.2)))
        .map(|(index, frame, scale)| (index, (frame[0], frame[1]), scale))
}

/// The X11 pixels per frame unit, at least 1, that map `frame` onto `window`
/// as `[x, y, w, h]`, or `None` when no scale does. Frames are whole units, so
/// each value may miss by up to one unit: `|f * scale - w| <= scale`. 1 when
/// it fits; otherwise the width ratio, held inside what every value allows.
fn fitting_scale(frame: [f64; 4], window: [f64; 4]) -> Option<f64> {
    let (mut low, mut high) = (1.0_f64, f64::INFINITY);
    for (f, w) in frame.into_iter().zip(window) {
        if f * w < 0.0 {
            return None;
        }
        let (f, w) = (f.abs(), w.abs());
        low = low.max(w / (f + 1.0));
        if f > 1.0 {
            high = high.min(w / (f - 1.0));
        }
    }
    if low > high || frame[2] <= 0.0 || frame[3] <= 0.0 {
        return None;
    }
    Some(if low == 1.0 {
        1.0
    } else {
        (window[2] / frame[2]).clamp(low, high)
    })
}

/// `[x, y, w, h]` in whole pixels of the image.
type Pixels = [i64; 4];

/// Append ` @(cx,cy) WxH` to each text row that has a rectangle in the image,
/// the space `click` x,y use: an indexed row from its element, and the others
/// from `display`, in walk order. `None` when no row has one. Rows keep their
/// order and indices.
fn annotate_markdown_with_frames(
    markdown: &str,
    elements: &[Value],
    display: &[Option<Pixels>],
) -> Option<String> {
    let seen = |pixels: Option<Pixels>| pixels.filter(|[_, _, w, h]| *w > 0 && *h > 0);
    let indexed: HashMap<u64, Pixels> = elements
        .iter()
        .filter_map(|entry| {
            let frame = sides(&entry["screenshot_frame"])?.map(|side| side.round() as i64);
            Some((entry["element_index"].as_u64()?, seen(Some(frame))?))
        })
        .collect();
    let body = |line: &str| line.trim_start_matches([' ', '-', '+', '~']).to_owned();
    let unindexed = |line: &str| {
        let body = body(line);
        !body.starts_with('[') && !body.is_empty()
    };
    // The rows align only when the counts agree, which a filtered read's do
    // not.
    let aligned = markdown.lines().filter(|line| unindexed(line)).count() == display.len();
    let mut display = display.iter().copied().filter(|_| aligned);
    let mut changed = false;
    let mut out = String::with_capacity(markdown.len() + indexed.len() * 18);
    for line in markdown.split_inclusive('\n') {
        let text = line.trim_end_matches('\n');
        let index = body(text)
            .strip_prefix('[')
            .and_then(|rest| rest.split_once(']')?.0.parse().ok());
        let frame = match index {
            Some(index) => indexed.get(&index).copied(),
            None if unindexed(text) => seen(display.next().flatten()),
            None => None,
        };
        out.push_str(text);
        if let Some([x, y, w, h]) = frame {
            changed = true;
            out.push_str(&format!(" @({},{}) {w}x{h}", x + w / 2, y + h / 2));
        }
        out.push_str(&line[text.len()..]);
    }
    changed.then_some(out)
}

#[cfg(test)]
mod tests;
