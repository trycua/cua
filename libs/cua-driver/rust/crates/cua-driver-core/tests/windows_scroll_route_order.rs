// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A background scroll must try the indexed UIA `ScrollPattern` route before it
//! refuses a Chromium/Electron/WebView2 top level. Refusing first took away a
//! route that works (the UIA channel reaches the renderer's scroll container
//! when `WM_VSCROLL` is dropped), so an indexed scroll the driver could perform
//! came back as `background_unavailable`.
//!
//! The Windows tool only builds on Windows, so the ordering is pinned from the
//! source and runs on every host.

#[test]
fn background_scroll_tries_uia_before_any_refusal() {
    let source = include_str!("../../platform-windows/src/tools/scroll.rs").replace("\r\n", "\n");
    // The window-scoped execute path starts at the argument parsing that
    // follows the desktop-scope wheel branch.
    let start = source
        .find("let (elem_idx, hwnd_opt, admitted) = resolved.into_parts")
        .expect("window-scoped scroll path");
    let path = &source[start..];
    let uia = path
        .find("crate::uia::scroll::scroll_element(")
        .expect("UIA scroll route");
    let before_uia = &path[..uia];
    assert!(
        !before_uia.contains("background_unavailable_error"),
        "a background_unavailable refusal runs before the UIA scroll route"
    );
    assert!(
        !before_uia.contains("is_chromium_target_window"),
        "a Chromium check gates the UIA scroll route"
    );
    // The refusal is still there for when every route fails.
    assert!(path[uia..].contains("would_be_silently_dropped(hwnd, EventKind::MouseScroll)"));
}
