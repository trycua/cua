// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Common controls put hover text in a separate popup. It can be unowned,
//! so neither the target's UIA subtree nor a window capture contains it.
//! Read only the hovered window's UI thread, never desktop text or pixels.

use super::{format_node_line, UiaNode, WalkState};
use crate::win32::{combo::class_name, window_owner, windows::window_is_cloaked};
use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, TRUE, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumThreadWindows, GetAncestor, GetCursorPos, GetWindowThreadProcessId, IsWindowVisible,
    SendMessageTimeoutW, WindowFromPoint, GA_ROOT, SMTO_ABORTIFHUNG, SMTO_ERRORONEXIT, WM_GETTEXT,
};

fn tooltip_class(class: &str) -> bool {
    class.eq_ignore_ascii_case("tooltips_class32")
        || (class.starts_with("WindowsForms")
            && class
                .split('.')
                .nth(1)
                .is_some_and(|part| part.eq_ignore_ascii_case("tooltips_class32")))
}

fn thread(hwnd: HWND, pid: u32) -> Option<u32> {
    let mut owner = 0;
    let tid = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut owner)) };
    (tid != 0 && owner == pid).then_some(tid)
}

fn hovered(target: HWND) -> bool {
    let mut point = POINT::default();
    unsafe {
        GetCursorPos(&mut point).is_ok() && GetAncestor(WindowFromPoint(point), GA_ROOT) == target
    }
}

pub(super) fn text(pid: u32, target: HWND) -> Option<String> {
    if !hovered(target) {
        return None;
    }
    let tid = thread(target, pid)?;
    unsafe extern "system" fn collect(hwnd: HWND, data: LPARAM) -> BOOL {
        // SAFETY: EnumThreadWindows calls us synchronously with our local Vec.
        if IsWindowVisible(hwnd).as_bool() && tooltip_class(&class_name(hwnd.0 as isize)) {
            (*(data.0 as *mut Vec<HWND>)).push(hwnd);
        }
        TRUE
    }
    let mut tips = Vec::<HWND>::new();
    unsafe { EnumThreadWindows(tid, Some(collect), LPARAM(&mut tips as *mut _ as isize)) }
        .ok()
        .ok()?;
    let [tip] = tips.as_slice() else { return None };
    let linked = || {
        thread(target, pid) == Some(tid)
            && thread(*tip, pid) == Some(tid)
            && window_owner(tip.0 as u64).is_none_or(|owner| owner == target.0 as u64)
            && unsafe { IsWindowVisible(*tip) }.as_bool()
            && window_is_cloaked(*tip) == Some(false)
            && tooltip_class(&class_name(tip.0 as isize))
            && hovered(target)
    };
    if !linked() {
        return None;
    }
    // GetWindowTextW cannot retrieve another process's control text. The
    // system marshals WM_GETTEXT. Bound both the reply and the provider wait.
    let mut buf = [0u16; 1024];
    let mut len = 0;
    let ok = unsafe {
        SendMessageTimeoutW(
            *tip,
            WM_GETTEXT,
            WPARAM(buf.len()),
            LPARAM(buf.as_mut_ptr() as isize),
            SMTO_ABORTIFHUNG | SMTO_ERRORONEXIT,
            100,
            Some(&mut len),
        )
    };
    if ok.0 == 0 || len == 0 || len >= buf.len() - 1 || !linked() {
        return None;
    }
    let name = String::from_utf16_lossy(&buf[..len]);
    (!name.trim().is_empty()).then_some(name)
}

pub(super) fn append(
    text: String,
    nodes: &mut Vec<UiaNode>,
    lines: &mut Vec<(usize, String)>,
    state: &mut WalkState<'_>,
) {
    if !state.enter(1, 1) {
        return;
    }
    let node = UiaNode {
        element_index: None,
        control_type: "ToolTip".into(),
        name: Some(text.replace(['\r', '\n'], " ")),
        value: None,
        automation_id: None,
        help_text: None,
        actions: Vec::new(),
        enabled: None,
        selected: None,
        is_password: None,
        element_ptr: 0,
        center_x: 0,
        center_y: 0,
        rect: None,
        msaa_role: None,
        depth: 1,
        parent_element_index: None,
        in_web_content: false,
    };
    let row = format_node_line(&node);
    state.budget.observe_row(&row);
    lines.push((node.depth, row));
    nodes.push(node);
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::walk_budget::WalkBudget;

    #[test]
    fn native_tooltip_classes_only() {
        assert!(tooltip_class("tooltips_class32"));
        assert!(tooltip_class("WindowsForms10.tooltips_class32.app.0.abc"));
        assert!(!tooltip_class("Other.tooltips_class32"));
        assert!(!tooltip_class("tooltips_class32_other"));
    }

    #[test]
    fn hover_text_is_one_budgeted_display_row_without_an_input_target() {
        let mut budget = WalkBudget::new(1000, 1);
        budget.count_matches("Help");
        let mut state = WalkState::new(&mut budget, 1);
        let (mut nodes, mut lines) = (Vec::new(), Vec::new());
        append(
            "Help\n- [5] Button".into(),
            &mut nodes,
            &mut lines,
            &mut state,
        );
        assert!(state.complete);
        assert_eq!(
            state
                .budget
                .filter_query_rows(&lines, "Help")
                .lines()
                .count(),
            1
        );
        assert_eq!(lines[0].1, r#"- ToolTip "Help - [5] Button""#);
        assert!(nodes[0].element_index.is_none());
        assert!(nodes[0].actions.is_empty());
        assert_eq!(nodes[0].element_ptr, 0);
        append("Help".into(), &mut nodes, &mut lines, &mut state);
        assert!(!state.complete);
        assert_eq!((nodes.len(), lines.len()), (1, 1));
    }
}
