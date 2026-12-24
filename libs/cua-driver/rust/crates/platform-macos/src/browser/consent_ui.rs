// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Exact macOS handling for Chrome's browser-owned remote-debugging consent.

use std::time::{Duration, Instant};
use std::{collections::HashSet, iter};

use core_foundation::base::{CFEqual, CFRelease, CFTypeRef};
use cua_driver_core::browser::{
    BrowserConsentOutcome, BrowserConsentRequest, BrowserRefusal, BrowserRefusalCode,
};

use crate::ax::bindings::{kAXErrorSuccess, perform_action, AXUIElementRef};
use crate::ax::tree::{walk_native_chrome_bounded, AXNode, TreeWalkResult};

const CONSENT_MAX_ELEMENTS: usize = 5_000;

fn normalized_text(node: &AXNode) -> String {
    let mut parts = Vec::new();
    for text in [
        node.title.as_deref(),
        node.value.as_deref(),
        node.description.as_deref(),
        node.help.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        let text = text.trim().to_ascii_lowercase();
        if !text.is_empty() && !parts.contains(&text) {
            parts.push(text);
        }
    }
    parts.join(" ")
}

/// Collapse references to the same accessibility element. One sheet is
/// reachable both as its own prompt window and as a child of its parent
/// browser window; each walk hands back a distinct reference to it.
fn distinct_elements(mut elements: Vec<usize>) -> Vec<usize> {
    elements.sort_unstable();
    elements.dedup();
    let mut distinct: Vec<usize> = Vec::with_capacity(elements.len());
    for element in elements {
        if !distinct
            .iter()
            .any(|known| unsafe { CFEqual(*known as CFTypeRef, element as CFTypeRef) != 0 })
        {
            distinct.push(element);
        }
    }
    distinct
}

fn release_actionable_nodes(nodes: &[AXNode]) {
    for node in nodes.iter().filter(|node| node.element_index.is_some()) {
        unsafe { CFRelease(node.element_ptr as CFTypeRef) };
    }
}

/// Whether a window title is Chrome's own remote-debugging prompt.
fn is_consent_prompt_title(title: &str) -> bool {
    matches!(title.trim(), "Allow remote debugging?" | CHINESE_PROMPT)
}

/// Windows to inspect for the prompt, in order. Current Chrome on macOS
/// shows the prompt as its own window (an `AXSheet` root) attached to the
/// browser window that was active last, which need not be the approved one.
/// Those prompt windows are read first: they are tiny, so the driver finds
/// the exact sheet without first walking every large browser window. The
/// approved window and the other titled browser windows follow, for Chrome
/// builds that expose the sheet only as a child of its parent window.
fn consent_surface_ids(
    windows: impl IntoIterator<Item = crate::windows::WindowInfo>,
    pid: i32,
    approved_window_id: u32,
) -> Vec<u32> {
    let mut windows = windows
        .into_iter()
        .filter(|window| {
            window.pid == pid
                // Dia hosts its prompt in an untitled floating window.
                && (!window.title.trim().is_empty() || window.layer > 0)
                && window.bounds.width > 0.0
                && window.bounds.height > 0.0
        })
        .collect::<Vec<_>>();
    windows.sort_by_key(|window| std::cmp::Reverse(window.z_index));
    let (prompts, browsers): (Vec<_>, Vec<_>) = windows
        .into_iter()
        .partition(|window| is_consent_prompt_title(&window.title));
    let mut seen = HashSet::new();
    prompts
        .into_iter()
        .map(|window| window.window_id)
        .chain(iter::once(approved_window_id))
        .chain(browsers.into_iter().map(|window| window.window_id))
        .filter(|window_id| seen.insert(*window_id))
        .collect()
}

const DIA_PROMPT: &str = "Allow debugging connection?";

pub(super) const CHINESE_PROMPT: &str = "要允许远程调试吗？";
const CHINESE_WARNING: &str = "为进行调试，一款外部应用请求完全控制此 Chrome 会话，包括访问您保存的数据、Cookie 和网站数据，以及前往任意网址。";

fn has_text(node: &AXNode, expected: &str) -> bool {
    [
        node.title.as_deref(),
        node.value.as_deref(),
        node.description.as_deref(),
    ]
    .into_iter()
    .flatten()
    .any(|text| text.trim() == expected)
}

fn sheet_subtree(nodes: &[AXNode], sheet_index: usize) -> &[AXNode] {
    let end = nodes
        .iter()
        .enumerate()
        .skip(sheet_index + 1)
        .find(|(_, node)| node.depth <= nodes[sheet_index].depth)
        .map_or(nodes.len(), |(index, _)| index);
    &nodes[sheet_index..end]
}

fn chinese_sheet(sheet: &[AXNode]) -> bool {
    has_text(&sheet[0], CHINESE_PROMPT)
        && sheet[1..]
            .iter()
            .any(|node| has_text(node, CHINESE_WARNING))
}

fn dia_sheet(sheet: &[AXNode]) -> bool {
    sheet.iter().any(|node| has_text(node, DIA_PROMPT))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ConsentActions {
    allow: usize,
    cancel: usize,
}

#[derive(Clone, Copy, Debug)]
struct StructuralButton {
    element_ptr: usize,
    rect: [f64; 4], // [left, top, right, bottom]
    focused: bool,
}

fn ax_node_is_focused(node: &AXNode) -> bool {
    node.element_ptr != 0
        && unsafe {
            crate::ax::bindings::copy_bool_attr(node.element_ptr as AXUIElementRef, "AXFocused")
                == Some(true)
        }
}

fn has_nonempty_text(node: &AXNode) -> bool {
    [
        node.title.as_deref(),
        node.value.as_deref(),
        node.description.as_deref(),
    ]
    .into_iter()
    .flatten()
    .any(|text| !text.trim().is_empty())
}

fn valid_rect(frame: [f64; 4]) -> Option<[f64; 4]> {
    let [x, y, width, height] = frame;
    if !x.is_finite()
        || !y.is_finite()
        || !width.is_finite()
        || !height.is_finite()
        || width <= 1.0
        || height <= 1.0
    {
        return None;
    }
    let right = x + width;
    let bottom = y + height;
    (right.is_finite() && bottom.is_finite()).then_some([x, y, right, bottom])
}

fn edge_gap(first: [f64; 4], second: [f64; 4]) -> Option<f64> {
    if (first[1] - second[1]).abs() > 2.0 || (first[3] - second[3]).abs() > 2.0 {
        return None;
    }
    if first[2] <= second[0] {
        Some(second[0] - first[2])
    } else if second[2] <= first[0] {
        Some(first[0] - second[2])
    } else {
        None
    }
}

fn non_web_sheets(nodes: &[AXNode]) -> impl Iterator<Item = &[AXNode]> {
    nodes
        .iter()
        .enumerate()
        .filter(|(_, node)| node.role == "AXSheet")
        .map(|(index, _)| sheet_subtree(nodes, index))
        .filter(|sheet| !sheet.iter().any(|node| node.in_web_content))
}

fn is_explicit_consent_sheet(sheet: &[AXNode]) -> bool {
    chinese_sheet(sheet)
        || dia_sheet(sheet)
        || sheet.iter().any(|node| {
            let text = normalized_text(node);
            text.contains("remote debugging") || text.contains("remote-debugging")
        })
}

/// Paragraphs in Chromium's consent sheet (`DevToolsConnectionDialog`).
const CONSENT_PARAGRAPHS: usize = 2;

/// Whether a sheet holds exactly the consent sheet's paragraphs and no input
/// controls. Other Chromium sheets share its button row: the bookmark editor
/// ("New folder", Cancel, Save) has text fields and a folder tree, the web app
/// update review (Ignore, Uninstall, Update) names both app versions, and the
/// enhanced spell check prompt (help, Cancel, Enable) has one paragraph.
fn has_consent_content(sheet: &[AXNode]) -> bool {
    let paragraphs = sheet
        .iter()
        .filter(|node| node.role == "AXStaticText" && has_nonempty_text(node))
        .count();
    paragraphs == CONSENT_PARAGRAPHS && !sheet.iter().any(is_input_control)
}

fn is_input_control(node: &AXNode) -> bool {
    matches!(
        node.role.as_str(),
        "AXTextField"
            | "AXTextArea"
            | "AXComboBox"
            | "AXPopUpButton"
            | "AXCheckBox"
            | "AXRadioButton"
            | "AXOutline"
            | "AXTable"
            | "AXList"
    )
}

/// Language-independent matcher for Chromium's three-button remote-debugging
/// consent sheet: `[extra ("Turn off in settings"), cancel, allow]` in tree
/// child order, aligned in one horizontal row with a wider gap separating the
/// extra action from the Cancel/Allow pair (mirrors Linux #7587 and Windows
/// #7378). Returns `Ok(None)` for unrelated sheets so other native prompts
/// (e.g., 2-button Save dialogs) are skipped instead of refusing.
fn structural_sheet_actions(
    sheet: &[AXNode],
    is_focused: &impl Fn(&AXNode) -> bool,
) -> Result<Option<ConsentActions>, BrowserRefusal> {
    if sheet.iter().any(|node| node.in_web_content) || !has_consent_content(sheet) {
        return Ok(None);
    }
    let has_title = has_nonempty_text(&sheet[0])
        || sheet[1..]
            .iter()
            .any(|node| node.role == "AXHeading" && has_nonempty_text(node));
    if !has_title {
        return Ok(None);
    }

    let mut candidates: Vec<(usize, StructuralButton)> = Vec::new();
    for node in sheet[1..].iter().filter(|node| {
        node.role == "AXButton"
            && node.actions.iter().any(|action| action == "AXPress")
            && node.enabled != Some(false)
            && node.element_ptr != 0
    }) {
        let Some(rect) = node.frame.and_then(valid_rect) else {
            continue;
        };
        let button = StructuralButton {
            element_ptr: node.element_ptr,
            rect,
            focused: is_focused(node),
        };
        if let Some((existing_depth, existing)) = candidates
            .iter_mut()
            .find(|(_, existing)| existing.rect == button.rect)
        {
            if node.depth >= *existing_depth {
                *existing_depth = node.depth;
                *existing = button;
            }
        } else {
            candidates.push((node.depth, button));
        }
    }

    let [(_, extra), (_, cancel), (_, allow)] = candidates.as_slice() else {
        return Ok(None);
    };

    let (Some(extra_to_cancel), Some(cancel_to_allow), Some(_)) = (
        edge_gap(extra.rect, cancel.rect),
        edge_gap(cancel.rect, allow.rect),
        edge_gap(extra.rect, allow.rect),
    ) else {
        return Err(BrowserRefusal::new(
            BrowserRefusalCode::BrowserWrongTargetRefused,
            "the native Chromium consent buttons did not form one non-overlapping row",
        ));
    };

    let center_x = |button: &StructuralButton| (button.rect[0] + button.rect[2]) * 0.5;
    let cancel_between = (center_x(extra) < center_x(cancel) && center_x(cancel) < center_x(allow))
        || (center_x(allow) < center_x(cancel) && center_x(cancel) < center_x(extra));
    if !cancel_between {
        return Err(BrowserRefusal::new(
            BrowserRefusalCode::BrowserWrongTargetRefused,
            "the native Chromium consent buttons did not place cancel between extra and allow",
        ));
    }

    let cancel_width = cancel.rect[2] - cancel.rect[0];
    let allow_width = allow.rect[2] - allow.rect[0];
    if cancel_to_allow >= extra_to_cancel
        || cancel_to_allow > cancel_width.max(allow_width)
        || extra_to_cancel < cancel_to_allow * 2.0
    {
        return Err(BrowserRefusal::new(
            BrowserRefusalCode::BrowserWrongTargetRefused,
            "the native Chromium consent prompt had no uniquely separated standard button pair",
        ));
    }

    let focused: Vec<_> = [extra, cancel, allow]
        .into_iter()
        .filter(|button| button.focused)
        .collect();
    match focused.as_slice() {
        [] => {}
        [button] if button.element_ptr == cancel.element_ptr => {}
        _ => {
            return Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserWrongTargetRefused,
                "the native Chromium consent prompt focus contradicted its structural cancel button",
            ));
        }
    }

    Ok(Some(ConsentActions {
        allow: allow.element_ptr,
        cancel: cancel.element_ptr,
    }))
}

fn remote_debugging_sheet_present_with_focus(
    nodes: &[AXNode],
    is_focused: &impl Fn(&AXNode) -> bool,
) -> bool {
    non_web_sheets(nodes).any(|sheet| {
        is_explicit_consent_sheet(sheet)
            || matches!(
                structural_sheet_actions(sheet, is_focused),
                Ok(Some(_)) | Err(_)
            )
    })
}

fn exact_button_with_focus(
    nodes: &[AXNode],
    allow: bool,
    is_focused: &impl Fn(&AXNode) -> bool,
) -> Result<Option<usize>, BrowserRefusal> {
    let mut matches = Vec::new();
    for sheet in non_web_sheets(nodes) {
        if is_explicit_consent_sheet(sheet) {
            let chinese = chinese_sheet(sheet);
            let dia = dia_sheet(sheet);
            let mut allows = Vec::new();
            let mut cancels = Vec::new();
            for node in sheet.iter().filter(|node| {
                node.role == "AXButton" && node.actions.iter().any(|action| action == "AXPress")
            }) {
                let (is_allow, is_cancel) = if chinese {
                    (has_text(node, "允许"), has_text(node, "取消"))
                } else {
                    let text = normalized_text(node);
                    let id = node
                        .identifier
                        .as_deref()
                        .unwrap_or_default()
                        .to_ascii_lowercase();
                    (
                        matches!(text.as_str(), "allow" | "allow remote debugging")
                            || (id.contains("allow")
                                && (id.contains("debug") || id.contains("confirm"))),
                        text == "cancel" || (dia && text == "deny"),
                    )
                };
                if (is_allow && is_cancel)
                    || (chinese && (is_allow || is_cancel) && has_text(node, "在“设置”中关闭"))
                {
                    return Err(BrowserRefusal::new(
                        BrowserRefusalCode::BrowserWrongTargetRefused,
                        "a browser consent button matched conflicting decisions",
                    ));
                }
                if is_allow {
                    allows.push(node.element_ptr);
                }
                if is_cancel {
                    cancels.push(node.element_ptr);
                }
            }
            if chinese && (allows.len() != 1 || cancels.len() != 1) {
                return Err(BrowserRefusal::new(
                    BrowserRefusalCode::BrowserWrongTargetRefused,
                    "localized browser consent requires unique positive allow and cancel actions",
                ));
            }
            matches.extend(if allow { allows } else { cancels });
        } else if let Some(actions) = structural_sheet_actions(sheet, is_focused)? {
            matches.push(if allow { actions.allow } else { actions.cancel });
        }
    }
    match matches.as_slice() {
        [] => Ok(None),
        [element] => Ok(Some(*element)),
        _ => Err(BrowserRefusal::new(
            BrowserRefusalCode::BrowserWrongTargetRefused,
            "multiple browser consent actions matched the requested decision",
        )),
    }
}

#[cfg(test)]
fn remote_debugging_sheet_present(nodes: &[AXNode]) -> bool {
    remote_debugging_sheet_present_with_focus(nodes, &|_| false)
}

#[cfg(test)]
fn exact_allow_button(nodes: &[AXNode]) -> Result<Option<usize>, BrowserRefusal> {
    exact_button_with_focus(nodes, true, &|_| false)
}

#[cfg(test)]
fn exact_cancel_button(nodes: &[AXNode]) -> Result<Option<usize>, BrowserRefusal> {
    exact_button_with_focus(nodes, false, &|_| false)
}

struct ConsentTrees(Vec<Vec<AXNode>>);

impl ConsentTrees {
    fn push(&mut self, tree: TreeWalkResult) -> Result<(), BrowserRefusal> {
        let incomplete = tree.truncated || tree.walk.truncated();
        self.0.push(tree.nodes);
        if incomplete {
            return Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserWrongTargetRefused,
                "browser consent observation was truncated",
            ));
        }
        Ok(())
    }
}

impl Drop for ConsentTrees {
    fn drop(&mut self) {
        for nodes in &self.0 {
            release_actionable_nodes(nodes);
        }
    }
}

fn read_consent_trees(pid: i32, window_id: u32) -> Result<ConsentTrees, BrowserRefusal> {
    let mut trees = ConsentTrees(Vec::new());
    // all_windows() is layer-0 only; Dia's prompt floats above it.
    let dia = crate::apps::bundle_id_for_pid(pid)
        .is_some_and(|bundle_id| bundle_id == "company.thebrowser.dia");
    let floating = if dia {
        crate::windows::pid_on_screen_windows_any_layer(pid)
    } else {
        Vec::new()
    };
    let windows = crate::windows::all_windows()
        .into_iter()
        .chain(floating.into_iter().filter(|window| window.layer > 0));
    for candidate in consent_surface_ids(windows, pid, window_id) {
        trees.push(walk_native_chrome_bounded(
            pid,
            candidate,
            CONSENT_MAX_ELEMENTS,
        ))?;
    }
    Ok(trees)
}

fn settled_after_scan(
    accepted_prompt: bool,
    prompt_present: bool,
    deadline_expired: bool,
    attempt: u8,
) -> Result<Option<BrowserConsentOutcome>, BrowserRefusal> {
    if accepted_prompt && !prompt_present {
        return Ok(Some(BrowserConsentOutcome::Accepted));
    }
    if deadline_expired {
        return Err(BrowserRefusal::new(
            BrowserRefusalCode::BrowserWrongTargetRefused,
            format!(
                "Chrome remote-debugging consent did not settle for reconnect attempt {attempt}"
            ),
        ));
    }
    Ok(None)
}

/// Dismiss any exact Chrome-owned remote-debugging sheet before teardown.
/// Turning off the setting does not reliably close a sheet that an existing
/// WebSocket connection already presented.
pub fn dismiss(pid: i32, approved_window_id: u32) -> Result<bool, BrowserRefusal> {
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut dismissed = false;
    loop {
        let trees = read_consent_trees(pid, approved_window_id)?;
        let prompt_present = trees
            .0
            .iter()
            .any(|nodes| remote_debugging_sheet_present_with_focus(nodes, &ax_node_is_focused));
        if !prompt_present {
            return Ok(dismissed);
        }

        let mut candidates = Vec::new();
        for nodes in &trees.0 {
            if let Some(element) = exact_button_with_focus(nodes, false, &ax_node_is_focused)? {
                candidates.push(element);
            }
        }
        let candidates = distinct_elements(candidates);
        let pressed = match candidates.as_slice() {
            [element] => unsafe { perform_action(*element as AXUIElementRef, "AXPress") },
            [] => {
                return Err(BrowserRefusal::new(
                    BrowserRefusalCode::BrowserWrongTargetRefused,
                    "the exact remote-debugging consent sheet exposed no semantic cancel action",
                ));
            }
            _ => {
                return Err(BrowserRefusal::new(
                    BrowserRefusalCode::BrowserWrongTargetRefused,
                    "multiple Chrome-owned remote-debugging consent sheets exposed semantic cancel actions",
                ));
            }
        };
        if pressed != kAXErrorSuccess {
            return Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserWrongTargetRefused,
                "the exact browser consent cancel action became stale before AXPress",
            ));
        }
        drop(trees);
        dismissed = true;
        if Instant::now() >= deadline {
            return Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserWrongTargetRefused,
                "the remote-debugging consent sheet remained after its exact cancel action",
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

pub async fn handle(
    request: BrowserConsentRequest,
) -> Result<BrowserConsentOutcome, BrowserRefusal> {
    let pid = i32::try_from(request.pid).map_err(|_| {
        BrowserRefusal::new(
            BrowserRefusalCode::BrowserWrongTargetRefused,
            "the approved browser pid is outside the macOS process-id range",
        )
    })?;
    let window_id = u32::try_from(request.window_id).map_err(|_| {
        BrowserRefusal::new(
            BrowserRefusalCode::BrowserWrongTargetRefused,
            "the approved browser window is outside the macOS window-id range",
        )
    })?;
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut saw_prompt = false;
    let mut accepted_prompt = false;
    loop {
        let trees = tokio::task::spawn_blocking(move || read_consent_trees(pid, window_id))
            .await
            .map_err(|error| {
                BrowserRefusal::new(
                    BrowserRefusalCode::BrowserRouteUnavailable,
                    format!("could not inspect the browser consent UI: {error}"),
                )
            })??;
        let prompt_present = trees
            .0
            .iter()
            .any(|nodes| remote_debugging_sheet_present_with_focus(nodes, &ax_node_is_focused));
        saw_prompt |= prompt_present;
        if let Some(outcome) = settled_after_scan(
            accepted_prompt,
            prompt_present,
            Instant::now() >= deadline,
            request.attempt,
        )? {
            return Ok(outcome);
        }
        let mut candidates = Vec::new();
        for nodes in &trees.0 {
            if let Some(element) = exact_button_with_focus(nodes, true, &ax_node_is_focused)? {
                candidates.push(element);
            }
        }
        let candidates = distinct_elements(candidates);
        if let [element] = candidates.as_slice() {
            // AXPress is a synchronous cross-process call that can block for
            // seconds on a busy browser. Run it as one blocking section, with
            // no await between the declared consent boundary and the press,
            // so a cancelled caller cannot see "not started" and then have
            // the press happen anyway.
            let pressed = cua_driver_core::blocking::run_blocking_section(|| {
                request
                    .action
                    .perform(|| unsafe { perform_action(*element as AXUIElementRef, "AXPress") })
            });
            drop(trees);
            if pressed != kAXErrorSuccess {
                return Err(BrowserRefusal::new(
                    BrowserRefusalCode::BrowserWrongTargetRefused,
                    "the exact browser consent action became stale before AXPress",
                ));
            }
            // Chrome can queue more than one browser-owned consent sheet when
            // an earlier connection attempt was interrupted. Do not report
            // acceptance merely because AXPress returned success: keep
            // inspecting the exact approved process until every matching
            // sheet is gone, or the bounded deadline/ambiguity checks refuse.
            accepted_prompt = true;
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        }
        drop(trees);
        if candidates.len() > 1 {
            return Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserWrongTargetRefused,
                "multiple Chrome-owned remote-debugging consent sheets exposed semantic allow actions",
            ));
        }
        if saw_prompt && !prompt_present {
            return Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserConsentRevoked,
                "the person dismissed the browser consent sheet",
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirmed_closed_sheet_wins_over_elapsed_deadline() {
        assert_eq!(
            settled_after_scan(true, false, true, 1).unwrap(),
            Some(BrowserConsentOutcome::Accepted)
        );
        assert_eq!(
            settled_after_scan(true, true, true, 1).unwrap_err().code,
            BrowserRefusalCode::BrowserWrongTargetRefused
        );
        assert_eq!(
            settled_after_scan(false, false, true, 1).unwrap_err().code,
            BrowserRefusalCode::BrowserWrongTargetRefused
        );
    }

    fn node(role: &str, depth: usize, title: Option<&str>, actions: &[&str]) -> AXNode {
        AXNode {
            element_index: (!actions.is_empty()).then_some(0),
            role: role.to_owned(),
            title: title.map(str::to_owned),
            value: None,
            description: None,
            placeholder: None,
            subrole: None,
            identifier: None,
            help: None,
            actions: actions.iter().map(|value| (*value).to_owned()).collect(),
            custom_actions: vec![],
            element_ptr: 7,
            depth,
            parent_element_index: None,
            frame: None,
            value_state: None,
            value_description: None,
            min_value: None,
            max_value: None,
            enabled: None,
            selected: None,
            url: None,
            in_web_content: false,
        }
    }

    #[tokio::test]
    async fn cancelled_scan_releases_late_blocking_result() {
        use core_foundation::base::{CFGetRetainCount, CFRetain, TCFType};
        use core_foundation::string::CFString;

        struct Finished(Option<tokio::sync::oneshot::Sender<()>>);
        impl Drop for Finished {
            fn drop(&mut self) {
                let _ = self.0.take().unwrap().send(());
            }
        }
        let value = CFString::new("consent-cancelled-scan-owned-reference");
        let ptr = value.as_concrete_TypeRef() as usize;
        let base = unsafe { CFGetRetainCount(ptr as CFTypeRef) };
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (finish_tx, finish_rx) = std::sync::mpsc::channel();
        let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
        let scan = tokio::task::spawn_blocking(move || {
            let mut element = node("AXButton", 0, Some("Allow"), &["AXPress"]);
            element.element_ptr = unsafe { CFRetain(ptr as CFTypeRef) } as usize;
            let owned = ConsentTrees(vec![vec![element]]);
            ready_tx.send(()).unwrap();
            finish_rx.recv().unwrap();
            // Tuple fields drop in order: release the native reference before signalling.
            (owned, Finished(Some(dropped_tx)))
        });
        ready_rx.await.unwrap();
        assert_eq!(unsafe { CFGetRetainCount(ptr as CFTypeRef) }, base + 1);
        drop(scan);
        finish_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), dropped_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(unsafe { CFGetRetainCount(ptr as CFTypeRef) }, base);
    }

    #[test]
    fn matcher_requires_sheet_prompt_and_unique_press_action() {
        let nodes = vec![
            node("AXWindow", 0, Some("Chrome"), &[]),
            node("AXSheet", 1, Some("Allow remote debugging?"), &[]),
            node("AXButton", 2, Some("Cancel"), &["AXPress"]),
            node("AXButton", 2, Some("Allow"), &["AXPress"]),
        ];
        assert_eq!(exact_allow_button(&nodes).unwrap(), Some(7));

        let no_sheet = vec![node("AXButton", 1, Some("Allow"), &["AXPress"])];
        assert_eq!(exact_allow_button(&no_sheet).unwrap(), None);
    }

    #[test]
    fn matcher_refuses_ambiguous_allow_actions() {
        let nodes = vec![
            node("AXSheet", 1, Some("Allow remote debugging?"), &[]),
            node("AXButton", 2, Some("Allow"), &["AXPress"]),
            node("AXButton", 2, Some("Allow"), &["AXPress"]),
        ];
        assert_eq!(
            exact_allow_button(&nodes).unwrap_err().code,
            BrowserRefusalCode::BrowserWrongTargetRefused
        );
    }

    #[test]
    fn cancel_matcher_requires_remote_debugging_sheet() {
        let nodes = vec![
            node("AXWindow", 0, Some("Chrome"), &[]),
            node("AXSheet", 1, Some("Allow remote debugging?"), &[]),
            node("AXButton", 2, Some("Cancel"), &["AXPress"]),
            node("AXButton", 2, Some("Allow"), &["AXPress"]),
        ];
        assert_eq!(exact_cancel_button(&nodes).unwrap(), Some(7));

        let unrelated = vec![
            node("AXSheet", 1, Some("Save changes?"), &[]),
            node("AXButton", 2, Some("Cancel"), &["AXPress"]),
        ];
        assert_eq!(exact_cancel_button(&unrelated).unwrap(), None);
    }

    #[test]
    fn consent_surfaces_read_prompt_windows_first_then_approved_then_frontmost() {
        let window = |window_id, title: &str, z_index| crate::windows::WindowInfo {
            window_id,
            pid: 42,
            app_name: "Google Chrome".to_owned(),
            title: title.to_owned(),
            bounds: crate::windows::WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 1200.0,
                height: 800.0,
            },
            layer: 0,
            z_index: Some(z_index),
            is_on_screen: true,
            current_space_id: None,
            on_current_space: Some(true),
            space_ids: None,
        };
        assert_eq!(
            consent_surface_ids(
                [
                    window(7, "Approved", 10),
                    window(8, "Frontmost", 30),
                    window(9, "Allow remote debugging?", 40),
                    window(11, CHINESE_PROMPT, 5),
                    window(12, "", 50),
                ],
                42,
                7,
            ),
            vec![9, 11, 7, 8]
        );
    }

    #[test]
    fn the_same_sheet_seen_through_two_windows_is_one_candidate() {
        use core_foundation::base::TCFType;
        use core_foundation::string::CFString;
        let first = CFString::new("consent-sheet-allow");
        let second = CFString::new("consent-sheet-allow");
        let other = CFString::new("another-sheet-allow");
        let first = first.as_concrete_TypeRef() as usize;
        let second = second.as_concrete_TypeRef() as usize;
        let other = other.as_concrete_TypeRef() as usize;
        assert_eq!(distinct_elements(vec![first, second]).len(), 1);
        assert_eq!(distinct_elements(vec![first, first]).len(), 1);
        assert_eq!(distinct_elements(vec![first, other, second]).len(), 2);
    }

    #[test]
    fn dia_prompt_matches_its_own_wording_and_untitled_floating_window() {
        // Captured from Dia 1.53: a full-screen untitled window hosts the sheet.
        let mut prompt = node("AXTextArea", 2, None, &["AXShowMenu"]);
        prompt.value = Some("Allow debugging connection?".to_owned());
        let mut allow = node("AXButton", 2, Some("Allow"), &["AXPress"]);
        allow.element_ptr = 11;
        let mut deny = node("AXButton", 2, Some("Deny"), &["AXPress"]);
        deny.element_ptr = 12;
        let nodes = vec![
            node("AXWindow", 0, None, &["AXRaise"]),
            node("AXSheet", 1, None, &["AXRaise"]),
            prompt,
            allow,
            deny.clone(),
        ];
        assert_eq!(exact_allow_button(&nodes).unwrap(), Some(11));
        assert_eq!(exact_cancel_button(&nodes).unwrap(), Some(12));

        // "Deny" only declines inside Dia's own prompt.
        let chrome = vec![
            node("AXSheet", 1, Some("Allow remote debugging?"), &[]),
            deny,
        ];
        assert_eq!(exact_cancel_button(&chrome).unwrap(), None);

        let window = |window_id, title: &str, layer| crate::windows::WindowInfo {
            window_id,
            pid: 42,
            app_name: "Dia".to_owned(),
            title: title.to_owned(),
            bounds: crate::windows::WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 400.0,
                height: 300.0,
            },
            layer,
            z_index: Some(window_id as usize),
            is_on_screen: true,
            current_space_id: None,
            on_current_space: Some(true),
            space_ids: None,
        };
        assert_eq!(
            consent_surface_ids([window(8, "", 0), window(9, "", 3)], 42, 7),
            vec![7, 9]
        );
    }

    fn captured_chinese_sheet() -> Vec<AXNode> {
        let mut nodes = vec![node("AXSheet", 1, Some("要允许远程调试吗？"), &[])];
        let mut warning = node("AXStaticText", 2, None, &[]);
        warning.value = Some("为进行调试，一款外部应用请求完全控制此 Chrome 会话，包括访问您保存的数据、Cookie 和网站数据，以及前往任意网址。".to_owned());
        nodes.push(warning);
        for (ptr, label) in [(25, "在“设置”中关闭"), (26, "取消"), (27, "允许")] {
            let mut button = node("AXButton", 2, None, &["AXPress"]);
            button.description = Some(label.to_owned());
            button.element_ptr = ptr;
            button.enabled = Some(true);
            nodes.push(button);
        }
        nodes
    }

    #[test]
    fn captured_fields_select_positive_decisions_only_inside_sheet() {
        let mut nodes = captured_chinese_sheet();
        nodes.insert(0, node("AXButton", 1, Some("允许"), &["AXPress"]));
        assert!(remote_debugging_sheet_present(&nodes));
        assert_eq!(exact_allow_button(&nodes).unwrap(), Some(27));
        assert_eq!(exact_cancel_button(&nodes).unwrap(), Some(26));
        nodes[3].identifier = Some("cancel".to_owned());
        assert_eq!(exact_cancel_button(&nodes).unwrap(), Some(26));
    }

    #[test]
    fn localized_purpose_cannot_come_from_identifier_or_title_alone() {
        for title in ["Save changes?", CHINESE_PROMPT] {
            let mut nodes = captured_chinese_sheet();
            nodes[0].title = Some(title.to_owned());
            nodes[1].value = None;
            nodes[4].identifier = Some("remote-debugging-allow".to_owned());
            assert!(!remote_debugging_sheet_present(&nodes));
            assert_eq!(exact_allow_button(&nodes).unwrap(), None);
            assert_eq!(exact_cancel_button(&nodes).unwrap(), None);
        }
    }

    #[test]
    fn localized_cancel_is_not_the_other_button() {
        let mut nodes = captured_chinese_sheet();
        nodes.remove(3);
        assert_eq!(
            exact_cancel_button(&nodes).unwrap_err().code,
            BrowserRefusalCode::BrowserWrongTargetRefused
        );
    }

    #[test]
    fn localized_decision_ambiguity_conflicts_and_web_content_refuse() {
        for case in 0..4 {
            let mut nodes = captured_chinese_sheet();
            match case {
                0 => nodes.push(nodes[4].clone()),
                1 => nodes.push(nodes[3].clone()),
                2 => nodes[4].title = Some("取消".to_owned()),
                _ => nodes[3].title = Some("在“设置”中关闭".to_owned()),
            }
            for result in [exact_allow_button(&nodes), exact_cancel_button(&nodes)] {
                assert_eq!(
                    result.unwrap_err().code,
                    BrowserRefusalCode::BrowserWrongTargetRefused
                );
            }
        }
        let mut nodes = captured_chinese_sheet();
        nodes[4].in_web_content = true;
        assert!(!remote_debugging_sheet_present(&nodes));
        assert_eq!(exact_allow_button(&nodes).unwrap(), None);
        assert_eq!(exact_cancel_button(&nodes).unwrap(), None);
    }

    #[test]
    fn reported_truncation_releases_all_owned_references_on_early_return() {
        use core_foundation::{
            array::CFArray,
            base::{CFGetRetainCount, CFRetain, TCFType},
            string::CFString,
        };
        use cua_driver_core::walk_budget::WalkBudget;
        let value = CFArray::from_CFTypes(&[CFString::new("owned")]);
        let ptr = value.as_CFTypeRef();
        let baseline = unsafe { CFGetRetainCount(ptr) };
        let result = (|| {
            let mut trees = ConsentTrees(Vec::new());
            for truncated in [false, true] {
                unsafe {
                    CFRetain(ptr);
                }
                let mut button = node("AXButton", 1, Some("Allow"), &["AXPress"]);
                button.element_ptr = ptr as usize;
                let mut budget = WalkBudget::nodes_only(1);
                if truncated {
                    budget.stop_for_timeout();
                }
                trees.push(TreeWalkResult {
                    nodes: vec![button],
                    tree_markdown: String::new(),
                    truncated: false,
                    depth_truncated: false,
                    walk: budget.outcome(),
                    window_scope: None,
                    ax_enumeration: None,
                    launch_wait_ms: 0,
                })?;
            }
            Ok::<_, BrowserRefusal>(())
        })();
        assert_eq!(
            result.unwrap_err().code,
            BrowserRefusalCode::BrowserWrongTargetRefused
        );
        assert_eq!(unsafe { CFGetRetainCount(ptr) }, baseline);
    }

    fn captured_sheet_with_frames(
        title: &str,
        body: &str,
        buttons: [(&str, usize, [f64; 4]); 3],
    ) -> Vec<AXNode> {
        let mut sheet = node("AXSheet", 1, Some(title), &["AXRaise"]);
        sheet.frame = Some([0.0, 0.0, 448.0, 240.0]);
        let mut heading = node("AXHeading", 3, Some(title), &["AXShowMenu"]);
        heading.description = Some(title.to_owned());
        heading.enabled = Some(true);
        let mut warning = node("AXStaticText", 3, None, &["AXShowMenu"]);
        warning.value = Some(body.to_owned());
        warning.enabled = Some(true);
        let mut second = warning.clone();
        second.value = Some("Second paragraph".to_owned());
        let mut nodes = vec![sheet, heading, warning, second];
        for (label, ptr, frame) in buttons {
            let mut button = node("AXButton", 3, Some(label), &["AXPress"]);
            button.description = Some(label.to_owned());
            button.element_ptr = ptr;
            button.enabled = Some(true);
            button.frame = Some(frame);
            nodes.push(button);
        }
        nodes
    }

    // Captured live from Chrome 159.0.8154.109 on macOS (ko locale).
    fn captured_korean_sheet() -> Vec<AXNode> {
        captured_sheet_with_frames(
            "원격 디버깅을 허용하시겠습니까?",
            "외부 앱에서 이 Chrome 세션을 완전히 제어하여 디버그하려고 합니다.",
            [
                ("설정에서 사용 중지", 31, [-175.0, -994.0, 130.0, 36.0]),
                ("취소", 32, [97.0, -994.0, 64.0, 36.0]),
                ("허용", 33, [169.0, -994.0, 64.0, 36.0]),
            ],
        )
    }

    // Captured live from Chrome 159.0.8154.109 on macOS (en-US locale).
    fn captured_english_sheet_frames() -> [(&'static str, usize, [f64; 4]); 3] {
        [
            ("Extra", 41, [1105.0, -641.0, 151.0, 36.0]),
            ("Cancel", 42, [1353.0, -641.0, 76.0, 36.0]),
            ("Allow", 43, [1437.0, -641.0, 76.0, 36.0]),
        ]
    }

    #[test]
    fn structural_matcher_selects_captured_korean_and_english_frames() {
        let ko = captured_korean_sheet();
        assert!(remote_debugging_sheet_present(&ko));
        assert_eq!(exact_allow_button(&ko).unwrap(), Some(33));
        assert_eq!(exact_cancel_button(&ko).unwrap(), Some(32));

        // Strip English wording so the captured Chrome 159 en-US geometry exercises
        // the structural path directly.
        let en_opaque = captured_sheet_with_frames(
            "Localized prompt title",
            "Localized warning body explaining full browser access.",
            captured_english_sheet_frames(),
        );
        assert!(remote_debugging_sheet_present(&en_opaque));
        assert_eq!(exact_allow_button(&en_opaque).unwrap(), Some(43));
        assert_eq!(exact_cancel_button(&en_opaque).unwrap(), Some(42));
    }

    #[test]
    fn structural_matcher_selects_captured_multi_locale_and_rtl_sheets() {
        // Captured live from Chrome 159.0.8154.109 on macOS (ja locale, 448x240).
        let ja = captured_sheet_with_frames(
            "リモート デバッグを許可しますか？",
            "外部アプリが、この Chrome セッションをデバッグするため完全に制御することを求めています。これには、保存されたデータ、Cookie、サイトデータへのアクセス、任意の URL への移動などが含まれます。",
            [
                ("[設定] でオフにする", 51, [-175.0, -994.0, 141.0, 36.0]),
                ("キャンセル", 52, [39.0, -994.0, 93.0, 36.0]),
                ("許可する", 53, [140.0, -994.0, 93.0, 36.0]),
            ],
        );
        assert!(remote_debugging_sheet_present(&ja));
        assert_eq!(exact_allow_button(&ja).unwrap(), Some(53));
        assert_eq!(exact_cancel_button(&ja).unwrap(), Some(52));

        // Captured live from Chrome 159.0.8154.109 on macOS (zh-TW locale, 448x220).
        let zh_tw = captured_sheet_with_frames(
            "允許遠端偵錯嗎？",
            "為進行偵錯，外部應用程式要求取得這個 Chrome 工作階段的完整權限，包括存取你儲存的資料、Cookie 和網站資料，以及前往任何網址。",
            [
                ("前往設定關閉", 54, [-175.0, -1004.0, 110.0, 36.0]),
                ("取消", 55, [5.0, -1004.0, 110.0, 36.0]),
                ("允許", 56, [123.0, -1004.0, 110.0, 36.0]),
            ],
        );
        assert!(remote_debugging_sheet_present(&zh_tw));
        assert_eq!(exact_allow_button(&zh_tw).unwrap(), Some(56));
        assert_eq!(exact_cancel_button(&zh_tw).unwrap(), Some(55));

        // Captured live from Chrome 159.0.8154.109 on macOS (zh-Hans locale, 448x200).
        // Exercise both the explicit Chinese path and the structural matcher directly.
        let zh_hans = captured_sheet_with_frames(
            "要允许远程调试吗？",
            "为进行调试，一款外部应用请求完全控制此 Chrome 会话，包括访问您保存的数据、Cookie 和网站数据，以及前往任意网址。",
            [
                ("在“设置”中关闭", 57, [-175.0, -1014.0, 123.0, 36.0]),
                ("取消", 58, [97.0, -1014.0, 64.0, 36.0]),
                ("允许", 59, [169.0, -1014.0, 64.0, 36.0]),
            ],
        );
        assert!(remote_debugging_sheet_present(&zh_hans));
        assert_eq!(exact_allow_button(&zh_hans).unwrap(), Some(59));
        assert_eq!(exact_cancel_button(&zh_hans).unwrap(), Some(58));
        assert_eq!(
            structural_sheet_actions(&zh_hans, &|_| false).unwrap(),
            Some(ConsentActions {
                allow: 59,
                cancel: 58,
            })
        );

        // Captured live from Chrome 159.0.8154.109 on macOS (de locale, 512x280).
        // Long European extra button gives the tightest observed gap (22px vs 8px = 2.75x).
        let de = captured_sheet_with_frames(
            "Remote-Fehlerbehebung zulassen?",
            "Eine externe App möchte die vollständige Kontrolle über diese Chrome-Sitzung erhalten, um Fehler zu beheben. Dazu gehören der Zugriff auf deine gespeicherten Daten, Cookies und Websitedaten sowie die Möglichkeit, eine beliebige URL aufzurufen.",
            [
                (
                    "In den Einstellungen deaktivieren",
                    61,
                    [-207.0, -974.0, 240.0, 36.0],
                ),
                ("Abbrechen", 62, [55.0, -974.0, 101.0, 36.0]),
                ("Zulassen", 63, [164.0, -974.0, 101.0, 36.0]),
            ],
        );
        assert!(remote_debugging_sheet_present(&de));
        assert_eq!(exact_allow_button(&de).unwrap(), Some(63));
        assert_eq!(exact_cancel_button(&de).unwrap(), Some(62));

        // Captured live from Chrome 159.0.8154.109 on macOS (ar locale, 448x240, RTL).
        // BiDi markers wrap the title and screen coordinates mirror (Allow left,
        // Cancel middle, Extra right) while child order stays [extra, cancel, allow].
        let ar = captured_sheet_with_frames(
            "\u{200f}\u{202b}السماح بتصحيح الأخطاء عن بُعد؟\u{202c}\u{200f}",
            "\u{200f}يريد تطبيق خارجي التحكّم بالكامل في جلسة Chrome هذه لتصحيح أخطائها، ويشمل ذلك الوصول إلى بياناتك المحفوظة وملفات تعريف الارتباط وبيانات الموقع الإلكتروني، وإمكانية الانتقال إلى أي عنوان URL.",
            [
                (
                    "الإيقاف من خلال \"الإعدادات\"",
                    64,
                    [51.0, -994.0, 182.0, 36.0],
                ),
                ("إلغاء", 65, [-103.0, -994.0, 64.0, 36.0]),
                ("سماح", 66, [-175.0, -994.0, 64.0, 36.0]),
            ],
        );
        assert!(remote_debugging_sheet_present(&ar));
        assert_eq!(exact_allow_button(&ar).unwrap(), Some(66));
        assert_eq!(exact_cancel_button(&ar).unwrap(), Some(65));
    }

    #[test]
    fn structural_matcher_checks_focus_contradictions() {
        let ko = captured_korean_sheet();
        let cancel_focused = |n: &AXNode| n.element_ptr == 32;
        let allow_focused = |n: &AXNode| n.element_ptr == 33;
        let extra_focused = |n: &AXNode| n.element_ptr == 31;
        let both_focused = |n: &AXNode| matches!(n.element_ptr, 32 | 33);

        assert_eq!(
            exact_button_with_focus(&ko, true, &cancel_focused).unwrap(),
            Some(33)
        );
        assert_eq!(
            exact_button_with_focus(&ko, false, &cancel_focused).unwrap(),
            Some(32)
        );
        assert_eq!(
            exact_button_with_focus(&ko, true, &|_| false).unwrap(),
            Some(33)
        );
        for contradicting in [
            &allow_focused as &dyn Fn(&AXNode) -> bool,
            &extra_focused,
            &both_focused,
        ] {
            assert_eq!(
                exact_button_with_focus(&ko, true, &contradicting)
                    .unwrap_err()
                    .code,
                BrowserRefusalCode::BrowserWrongTargetRefused
            );
            assert_eq!(
                exact_button_with_focus(&ko, false, &contradicting)
                    .unwrap_err()
                    .code,
                BrowserRefusalCode::BrowserWrongTargetRefused
            );
        }
    }

    #[test]
    fn structural_matcher_skips_web_content_missing_body_and_unrelated_sheets() {
        // Web content spoof must never match.
        let mut spoof = captured_korean_sheet();
        spoof[4].in_web_content = true;
        assert!(!remote_debugging_sheet_present(&spoof));
        assert_eq!(exact_allow_button(&spoof).unwrap(), None);
        assert_eq!(exact_cancel_button(&spoof).unwrap(), None);

        // Missing explanatory AXStaticText must be skipped.
        let mut no_body = captured_korean_sheet();
        no_body.retain(|n| n.role != "AXStaticText");
        assert!(!remote_debugging_sheet_present(&no_body));
        assert_eq!(exact_allow_button(&no_body).unwrap(), None);

        // Unrelated 2-button localized dialog (e.g. Save changes) must be skipped.
        let mut save_sheet = node("AXSheet", 1, Some("변경 사항을 저장하시겠습니까?"), &[]);
        save_sheet.frame = Some([0.0, 0.0, 320.0, 160.0]);
        let mut save_body = node("AXStaticText", 2, None, &[]);
        save_body.value = Some("저장하지 않으면 변경 내용이 손실됩니다.".to_owned());
        let mut save_cancel = node("AXButton", 2, Some("취소"), &["AXPress"]);
        save_cancel.element_ptr = 71;
        save_cancel.enabled = Some(true);
        save_cancel.frame = Some([160.0, 110.0, 64.0, 32.0]);
        let mut save_ok = node("AXButton", 2, Some("저장"), &["AXPress"]);
        save_ok.element_ptr = 72;
        save_ok.enabled = Some(true);
        save_ok.frame = Some([232.0, 110.0, 64.0, 32.0]);
        let unrelated = vec![save_sheet, save_body, save_cancel, save_ok];
        assert!(!remote_debugging_sheet_present(&unrelated));
        assert_eq!(exact_allow_button(&unrelated).unwrap(), None);

        // Unrelated 2-button sheet alongside a valid 3-button consent sheet is skipped.
        let mut combined = unrelated;
        combined.extend(captured_korean_sheet());
        assert!(remote_debugging_sheet_present(&combined));
        assert_eq!(exact_allow_button(&combined).unwrap(), Some(33));
        assert_eq!(exact_cancel_button(&combined).unwrap(), Some(32));
    }

    /// The consent sheet's button row under other wording, with `content` in
    /// place of its paragraphs.
    fn lookalike_sheet(title: &str, labels: [&str; 3], content: &[(&str, &str)]) -> Vec<AXNode> {
        let [extra, cancel, ok] = labels;
        let mut sheet = captured_sheet_with_frames(
            title,
            "",
            [
                (extra, 73, [100.0, 300.0, 96.0, 36.0]),
                (cancel, 74, [340.0, 300.0, 76.0, 36.0]),
                (ok, 75, [424.0, 300.0, 76.0, 36.0]),
            ],
        );
        sheet.retain(|n| n.role != "AXStaticText");
        for (role, text) in content {
            sheet.insert(2, node(role, 3, Some(text), &[]));
        }
        sheet
    }

    #[test]
    fn structural_matcher_skips_other_chromium_sheets_with_the_same_button_row() {
        let bookmark = ["New folder", "Cancel", "Save"];
        let name = ("AXStaticText", "Name");
        let url = ("AXStaticText", "URL");
        for mut sheet in [
            lookalike_sheet(
                "Edit bookmark",
                bookmark,
                &[name, url, ("AXTextField", "Name")],
            ),
            lookalike_sheet(
                "Edit bookmark",
                bookmark,
                &[name, url, ("AXOutline", "Folders")],
            ),
            lookalike_sheet(
                "Review app update",
                ["Ignore", "Uninstall", "Update"],
                &[
                    ("AXStaticText", "This app has an update"),
                    ("AXStaticText", "Old name"),
                    ("AXStaticText", "example.com"),
                    ("AXStaticText", "New name"),
                    ("AXStaticText", "example.com"),
                ],
            ),
            lookalike_sheet(
                "Use enhanced spell check?",
                ["Help", "Cancel", "Enable"],
                &[("AXStaticText", "Text you type is sent to Google")],
            ),
        ] {
            assert!(!remote_debugging_sheet_present(&sheet));
            assert_eq!(exact_allow_button(&sheet).unwrap(), None);
            assert_eq!(exact_cancel_button(&sheet).unwrap(), None);

            // A consent sheet open beside it is still the only match.
            sheet.extend(captured_korean_sheet());
            assert_eq!(exact_allow_button(&sheet).unwrap(), Some(33));
            assert_eq!(exact_cancel_button(&sheet).unwrap(), Some(32));
        }
    }

    #[test]
    fn structural_matcher_refuses_bad_geometry_and_multiple_consent_sheets() {
        // Evenly spaced buttons (extra_gap < 2 * standard_gap).
        let even = captured_sheet_with_frames(
            "원격 디버깅을 허용하시겠습니까?",
            "경고 본문",
            [
                ("설정", 81, [100.0, 300.0, 80.0, 36.0]),
                ("취소", 82, [190.0, 300.0, 80.0, 36.0]),
                ("허용", 83, [280.0, 300.0, 80.0, 36.0]),
            ],
        );
        assert_eq!(
            exact_allow_button(&even).unwrap_err().code,
            BrowserRefusalCode::BrowserWrongTargetRefused
        );

        // Misaligned vertical row (>2px diff).
        let misaligned = captured_sheet_with_frames(
            "원격 디버깅을 허용하시겠습니까?",
            "경고 본문",
            [
                ("설정", 84, [100.0, 305.0, 130.0, 36.0]),
                ("취소", 85, [340.0, 300.0, 64.0, 36.0]),
                ("허용", 86, [412.0, 300.0, 64.0, 36.0]),
            ],
        );
        assert_eq!(
            exact_allow_button(&misaligned).unwrap_err().code,
            BrowserRefusalCode::BrowserWrongTargetRefused
        );

        // Overlapping buttons.
        let overlapping = captured_sheet_with_frames(
            "원격 디버깅을 허용하시겠습니까?",
            "경고 본문",
            [
                ("설정", 87, [100.0, 300.0, 130.0, 36.0]),
                ("취소", 88, [340.0, 300.0, 64.0, 36.0]),
                ("허용", 89, [390.0, 300.0, 64.0, 36.0]),
            ],
        );
        assert_eq!(
            exact_allow_button(&overlapping).unwrap_err().code,
            BrowserRefusalCode::BrowserWrongTargetRefused
        );

        // Cancel not geometrically between extra and allow.
        let wrong_order = captured_sheet_with_frames(
            "원격 디버깅을 허용하시겠습니까?",
            "경고 본문",
            [
                ("설정", 91, [100.0, 300.0, 130.0, 36.0]),
                ("취소", 92, [412.0, 300.0, 64.0, 36.0]),
                ("허용", 93, [340.0, 300.0, 64.0, 36.0]),
            ],
        );
        assert_eq!(
            exact_allow_button(&wrong_order).unwrap_err().code,
            BrowserRefusalCode::BrowserWrongTargetRefused
        );

        // Two valid localized consent sheets in one tree refuse as ambiguous.
        let mut two = captured_korean_sheet();
        two.extend(captured_sheet_with_frames(
            "リモート デバッグを許可しますか？",
            "警告本文",
            [
                ("設定でオフにする", 94, [100.0, 300.0, 140.0, 36.0]),
                ("キャンセル", 95, [340.0, 300.0, 84.0, 36.0]),
                ("許可する", 96, [432.0, 300.0, 84.0, 36.0]),
            ],
        ));
        assert_eq!(
            exact_allow_button(&two).unwrap_err().code,
            BrowserRefusalCode::BrowserWrongTargetRefused
        );
    }
}
