// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Target-aware Chromium classification for Windows background input delivery.
//!
//! A pure Chromium/Electron window (`Chrome_WidgetWin_*`, `CefBrowser*`,
//! `Chrome_RenderWidgetHostHWND`) drops posted pointer and keyboard events and
//! is never eligible for classic Win32 `HMENU` shortcut posting.
//!
//! By contrast, a hybrid native window (such as a classic Win32/WPF app or WPS
//! Office `OpusApp` embedding a CEF or WebView2 pane) only contains Chromium
//! descendants alongside native controls. Treating *any* Chromium descendant
//! anywhere in the tree as disqualifying every `KeyCombo` prevents native
//! background routes from running even when focus is outside the embedded
//! browser.
//!
//! Classic Win32 `HMENU` shortcut routing applies only to hybrid hosts that
//! expose a classic Win32 `HMENU` (`GetMenu` returns non-null). Ribbon-only
//! hosts without a classic `HMENU` (such as modern ribbon-only WPS Office
//! `OpusApp`) have no classic menu bar, so `menu_shortcut::try_post` returns
//! `None` and background `KeyCombo` continues returning `background_unavailable`
//! until UIA/ribbon invocation is implemented separately. Raw posted `KeyCombo`
//! also remains refused by host-toolkit policy (including WPF, GTK, and generic
//! Win32) because posted modifier keys do not update `GetKeyState`.
//!
//! Kept free of Win32 types so the classification tests run on every host.

/// Maximum child-to-parent hops when verifying whether an HWND sits beneath a
/// Chromium ancestor before reaching its owning top-level frame.
const MAX_ANCESTOR_DEPTH: usize = 64;

/// Family of synthetic input events. Used together with the target HWND
/// to decide whether PostMessage will be silently dropped.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum EventKind {
    /// `WM_LBUTTONDOWN/UP`, `WM_RBUTTONDOWN/UP`, `WM_MBUTTONDOWN/UP`.
    MouseClick,
    /// `WM_MOUSEMOVE` (also covers drag intermediate steps).
    MouseMove,
    /// `WM_VSCROLL` / `WM_HSCROLL`.
    MouseScroll,
    /// `WM_KEYDOWN/UP` with no modifiers — plain key tap.
    Keystroke,
    /// `WM_KEYDOWN/UP` with modifiers — accelerator candidate (Ctrl+S etc).
    KeyCombo,
    /// `WM_CHAR` text input.
    TextInput,
}

impl EventKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::MouseClick => "mouse_click",
            Self::MouseMove => "mouse_move",
            Self::MouseScroll => "mouse_scroll",
            Self::Keystroke => "keystroke",
            Self::KeyCombo => "key_combo",
            Self::TextInput => "text_input",
        }
    }
}

/// Return true when `class_name` belongs to a Chromium, Electron, CEF, or
/// WebView2 window surface.
pub(crate) fn is_chromium_window_class(class_name: &str) -> bool {
    class_name.starts_with("Chrome_WidgetWin_")
        || class_name.starts_with("CefBrowser")
        || class_name == "Chrome_RenderWidgetHostHWND"
}

/// Walk `target` upward toward `owner` and report whether `target` is itself a
/// Chromium-family window or sits inside one.
///
/// Returns `Some(true)` on the first Chromium-family class encountered,
/// `Some(false)` once `owner` is reached without hitting one, and `None`
/// (fail-closed) when either handle is null, a class name cannot be read, the
/// parent chain ends before `owner`, or [`MAX_ANCESTOR_DEPTH`] is exceeded.
pub(crate) fn hwnd_in_chromium_subtree(
    target: u64,
    owner: u64,
    class_name: impl Fn(u64) -> Option<String>,
    parent: impl Fn(u64) -> u64,
) -> Option<bool> {
    if target == 0 || owner == 0 {
        return None;
    }
    let mut current = target;
    for _ in 0..MAX_ANCESTOR_DEPTH {
        if current == 0 {
            return None;
        }
        let cls = class_name(current)?;
        if is_chromium_window_class(&cls) {
            return Some(true);
        }
        if current == owner {
            return Some(false);
        }
        current = parent(current);
    }
    None
}

/// Walk `target` upward along its parent chain (up to [`MAX_ANCESTOR_DEPTH`]
/// hops) and report whether `target` is itself a Chromium-family window or sits
/// beneath one.
///
/// Used for a focused HWND outside the target frame (such as an owned
/// Chromium/CEF/WebView2 popup sharing a UI thread with the frame). Returns
/// `Some(true)` on the first Chromium-family class encountered, `Some(false)`
/// once the chain terminates at a null handle (the desktop window's `GA_PARENT`
/// in Win32) without hitting one, and `None` (fail-closed) when `target` is
/// null, a class name cannot be read, or [`MAX_ANCESTOR_DEPTH`] is exceeded.
pub(crate) fn hwnd_has_chromium_ancestor(
    target: u64,
    class_name: impl Fn(u64) -> Option<String>,
    parent: impl Fn(u64) -> u64,
) -> Option<bool> {
    if target == 0 {
        return None;
    }
    let mut current = target;
    for _ in 0..MAX_ANCESTOR_DEPTH {
        let cls = class_name(current)?;
        if is_chromium_window_class(&cls) {
            return Some(true);
        }
        let next = parent(current);
        if next == 0 {
            return Some(false);
        }
        current = next;
    }
    None
}

/// Observed keyboard-focus placement for a native top-level window that hosts
/// one or more embedded Chromium/CEF/WebView2 descendants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HybridFocus {
    /// At least one focused HWND inside the window — or an external focused
    /// HWND on one of its UI threads (such as an owned Chromium/CEF/WebView2
    /// popup) — sits at or beneath a Chromium-family window class.
    Chromium,
    /// At least one focused HWND inside the window is the native frame or a
    /// non-Chromium descendant, and every inspected focus (including any
    /// external focused HWND on the same UI threads) was readable and
    /// non-Chromium.
    Native,
    /// Every UI thread of the window and its descendants was inspected cleanly
    /// and none currently holds focus inside the window or in a Chromium-family
    /// external window (for example, an inactive background window, one shown
    /// with `SW_SHOWNOACTIVATE`, or focus sitting in a sibling native dialog).
    None,
    /// Focus or HWND ancestry could not be inspected reliably (null handle,
    /// enumeration cap exceeded, thread/focus query failure, unreadable class
    /// name, or broken parent chain). Callers fail closed on this state.
    Unknown,
}

/// Classify the focused HWNDs observed across all UI threads belonging to
/// `owner` and its descendants.
///
/// - `focused_in_owner` holds non-null focused HWNDs that are `owner` or a
///   child of `owner`.
/// - `focused_external` holds non-null focused HWNDs on those same UI threads
///   that are neither `owner` nor a child of `owner` (such as an owned Chromium
///   popup or a sibling native window). A Chromium-family class anywhere on an
///   external focus's parent chain fails closed to [`HybridFocus::Chromium`];
///   readable non-Chromium external windows do not count as native focus inside
///   `owner`.
///
/// Precedence is fail-closed: `Chromium` > `Unknown` > `Native` > `None`.
pub(crate) fn classify_focused_hwnds<F, P>(
    focused_in_owner: &[u64],
    focused_external: &[u64],
    owner: u64,
    class_name: F,
    parent: P,
) -> HybridFocus
where
    F: Fn(u64) -> Option<String>,
    P: Fn(u64) -> u64,
{
    if owner == 0 {
        return HybridFocus::Unknown;
    }
    let mut saw_native = false;
    let mut saw_unknown = false;
    for &focused in focused_in_owner {
        match hwnd_in_chromium_subtree(focused, owner, &class_name, &parent) {
            Some(true) => return HybridFocus::Chromium,
            None => saw_unknown = true,
            Some(false) => saw_native = true,
        }
    }
    for &focused in focused_external {
        match hwnd_has_chromium_ancestor(focused, &class_name, &parent) {
            Some(true) => return HybridFocus::Chromium,
            None => saw_unknown = true,
            Some(false) => {}
        }
    }
    if saw_unknown {
        HybridFocus::Unknown
    } else if saw_native {
        HybridFocus::Native
    } else {
        HybridFocus::None
    }
}

/// Outcome of the Chromium / hybrid-Chromium stage of
/// `delivery::would_be_silently_dropped`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HybridEventDecision {
    /// Posted input would be silently dropped (or focus/target is ambiguous).
    Drop,
    /// Keep the embedded-host allow branch without falling through to the
    /// outer wrapper's blanket rule (for example, clicks and text routes on a
    /// WPF-hosted WebView2 window).
    Allow,
    /// Not dropped by Chromium presence; continue evaluating the host window's
    /// own toolkit policy (including `posted_modifiers_are_ignored` for raw
    /// `KeyCombo` posts).
    DeferToHost,
}

/// Classify whether Chromium presence alone determines if a posted event of
/// `kind` on the target window would be silently dropped.
///
/// - A Chromium/Electron top-level window drops every event kind (#1623).
/// - A native window with no Chromium descendants defers straight to the host
///   toolkit without probing focus.
/// - A hybrid native window preserves `Drop` for `MouseMove`/`MouseScroll` and
///   `Allow` for `MouseClick`/`Keystroke`/`TextInput`. For `KeyCombo`, it
///   defers to the host toolkit only when keyboard focus is confirmed to be on
///   a native HWND (`HybridFocus::Native`); otherwise it fails closed with
///   `Drop`.
pub(crate) fn chromium_delivery_decision(
    kind: EventKind,
    is_chromium_toplevel: bool,
    has_chromium_descendant: impl FnOnce() -> bool,
    probe_focus: impl FnOnce() -> HybridFocus,
) -> HybridEventDecision {
    if is_chromium_toplevel {
        return HybridEventDecision::Drop;
    }
    if !has_chromium_descendant() {
        return HybridEventDecision::DeferToHost;
    }
    match kind {
        EventKind::MouseMove | EventKind::MouseScroll => HybridEventDecision::Drop,
        EventKind::MouseClick | EventKind::Keystroke | EventKind::TextInput => {
            HybridEventDecision::Allow
        }
        EventKind::KeyCombo => match probe_focus() {
            HybridFocus::Native => HybridEventDecision::DeferToHost,
            HybridFocus::Chromium | HybridFocus::None | HybridFocus::Unknown => {
                HybridEventDecision::Drop
            }
        },
    }
}

/// Return true when Chromium presence blocks posting a classic Win32 `HMENU`
/// `WM_COMMAND` shortcut for an explicit, window-level background `hotkey`.
///
/// Only hybrid hosts exposing a classic Win32 `HMENU` reach this check (ribbon-
/// only hosts without a classic `HMENU` return `None` earlier). A background
/// window normally has no thread focus (`HybridFocus::None`), so absent focus
/// does not disqualify the native frame's own menu bar. A Chromium top-level
/// window, an active focus inside a Chromium descendant or external Chromium-
/// family window on a shared UI thread (such as an owned popup), or an
/// unreadable focus state (`HybridFocus::Unknown`) blocks it.
pub(crate) fn chromium_blocks_menu_shortcut(
    is_chromium_toplevel: bool,
    has_chromium_descendant: impl FnOnce() -> bool,
    probe_focus: impl FnOnce() -> HybridFocus,
) -> bool {
    if is_chromium_toplevel {
        return true;
    }
    if !has_chromium_descendant() {
        return false;
    }
    !matches!(probe_focus(), HybridFocus::Native | HybridFocus::None)
}

/// Return true when an explicit `element_token` inside a hybrid native window
/// must be treated as targeting Chromium/web content.
///
/// Fails closed (`true`) when the element is inside web content or when its
/// HWND ancestry up to the owning frame could not be verified (`None`).
pub(crate) fn element_targets_chromium(
    in_web_content: bool,
    in_chromium_subtree: Option<bool>,
) -> bool {
    in_web_content || in_chromium_subtree.unwrap_or(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const OPUS_APP: u64 = 0x100;
    const MDI_CLIENT: u64 = 0x101;
    const WPS_DOC: u64 = 0x102;
    const CEF_BROWSER: u64 = 0x200;
    const CHROME_WIDGET_0: u64 = 0x201;
    const CHROME_RENDER: u64 = 0x202;
    const INTERMEDIATE_D3D: u64 = 0x203;
    const CHROME_TOP: u64 = 0x300;
    const UNREADABLE: u64 = 0x400;
    const DETACHED: u64 = 0x500;
    const CYCLE_A: u64 = 0x600;
    const CYCLE_B: u64 = 0x601;
    const DESKTOP: u64 = 0x700;
    const CHROME_POPUP: u64 = 0x701;
    const CHROME_POPUP_RENDER: u64 = 0x702;
    const CHROME_POPUP_D3D: u64 = 0x703;
    const CEF_POPUP: u64 = 0x704;
    const SIBLING_DIALOG: u64 = 0x710;
    const SIBLING_EDIT: u64 = 0x711;
    const UNREADABLE_EXTERNAL: u64 = 0x720;

    const ALL_KINDS: [EventKind; 6] = [
        EventKind::MouseClick,
        EventKind::MouseMove,
        EventKind::MouseScroll,
        EventKind::Keystroke,
        EventKind::KeyCombo,
        EventKind::TextInput,
    ];

    fn class_of(hwnd: u64) -> Option<String> {
        let name = match hwnd {
            OPUS_APP => "OpusApp",
            MDI_CLIENT => "MDIClient",
            WPS_DOC => "_WwG",
            CEF_BROWSER => "CefBrowserWindow",
            CHROME_WIDGET_0 => "Chrome_WidgetWin_0",
            CHROME_RENDER => "Chrome_RenderWidgetHostHWND",
            INTERMEDIATE_D3D => "Intermediate D3D Window",
            CHROME_TOP => "Chrome_WidgetWin_1",
            DETACHED | SIBLING_EDIT => "Edit",
            CYCLE_A | CYCLE_B => "Static",
            DESKTOP => "#32769",
            CHROME_POPUP => "Chrome_WidgetWin_1",
            CHROME_POPUP_RENDER => "Chrome_RenderWidgetHostHWND",
            CHROME_POPUP_D3D => "Intermediate D3D Window",
            CEF_POPUP => "CefBrowserWindow",
            SIBLING_DIALOG => "#32770",
            UNREADABLE | UNREADABLE_EXTERNAL => return None,
            _ => return None,
        };
        Some(name.to_owned())
    }

    fn parent_of(hwnd: u64) -> u64 {
        match hwnd {
            MDI_CLIENT | CEF_BROWSER | UNREADABLE => OPUS_APP,
            WPS_DOC => MDI_CLIENT,
            CHROME_WIDGET_0 => CEF_BROWSER,
            CHROME_RENDER => CHROME_WIDGET_0,
            INTERMEDIATE_D3D => CHROME_RENDER,
            CYCLE_A => CYCLE_B,
            CYCLE_B => CYCLE_A,
            CHROME_POPUP | CEF_POPUP | SIBLING_DIALOG | UNREADABLE_EXTERNAL => DESKTOP,
            CHROME_POPUP_RENDER => CHROME_POPUP,
            CHROME_POPUP_D3D => CHROME_POPUP_RENDER,
            SIBLING_EDIT => SIBLING_DIALOG,
            _ => 0,
        }
    }

    #[test]
    fn recognizes_chromium_window_classes_without_matching_native_hosts() {
        for cls in [
            "Chrome_WidgetWin_0",
            "Chrome_WidgetWin_1",
            "Chrome_WidgetWin_2",
            "CefBrowser",
            "CefBrowserWindow",
            "Chrome_RenderWidgetHostHWND",
        ] {
            assert!(is_chromium_window_class(cls), "{cls}");
        }
        for cls in [
            "OpusApp",
            "Notepad",
            "Edit",
            "HwndWrapper[App;;1234]",
            "Intermediate D3D Window",
            "Chrome_WidgetWin",
            "",
        ] {
            assert!(!is_chromium_window_class(cls), "{cls}");
        }
    }

    #[test]
    fn subtree_walk_distinguishes_native_and_chromium_descendants_and_fails_closed() {
        // Native frame and native descendants inside a hybrid OpusApp window.
        assert_eq!(
            hwnd_in_chromium_subtree(OPUS_APP, OPUS_APP, class_of, parent_of),
            Some(false)
        );
        assert_eq!(
            hwnd_in_chromium_subtree(WPS_DOC, OPUS_APP, class_of, parent_of),
            Some(false)
        );

        // Chromium descendants and deeper child surfaces inside them.
        for target in [
            CEF_BROWSER,
            CHROME_WIDGET_0,
            CHROME_RENDER,
            INTERMEDIATE_D3D,
        ] {
            assert_eq!(
                hwnd_in_chromium_subtree(target, OPUS_APP, class_of, parent_of),
                Some(true),
                "0x{target:x}"
            );
        }

        // Direct Chromium/Electron top-level frame.
        assert_eq!(
            hwnd_in_chromium_subtree(CHROME_TOP, CHROME_TOP, class_of, parent_of),
            Some(true)
        );

        // Unreadable, detached, cyclic, and null handles fail closed as None.
        assert_eq!(
            hwnd_in_chromium_subtree(UNREADABLE, OPUS_APP, class_of, parent_of),
            None
        );
        assert_eq!(
            hwnd_in_chromium_subtree(DETACHED, OPUS_APP, class_of, parent_of),
            None
        );
        assert_eq!(
            hwnd_in_chromium_subtree(CYCLE_A, OPUS_APP, class_of, parent_of),
            None
        );
        assert_eq!(
            hwnd_in_chromium_subtree(0, OPUS_APP, class_of, parent_of),
            None
        );
        assert_eq!(
            hwnd_in_chromium_subtree(WPS_DOC, 0, class_of, parent_of),
            None
        );
    }

    #[test]
    fn external_ancestor_walk_detects_chromium_popups_and_fails_closed() {
        for target in [
            CHROME_POPUP,
            CHROME_POPUP_RENDER,
            CHROME_POPUP_D3D,
            CEF_POPUP,
        ] {
            assert_eq!(
                hwnd_has_chromium_ancestor(target, class_of, parent_of),
                Some(true),
                "0x{target:x}"
            );
        }
        assert_eq!(
            hwnd_has_chromium_ancestor(SIBLING_EDIT, class_of, parent_of),
            Some(false)
        );
        assert_eq!(
            hwnd_has_chromium_ancestor(SIBLING_DIALOG, class_of, parent_of),
            Some(false)
        );
        assert_eq!(
            hwnd_has_chromium_ancestor(UNREADABLE_EXTERNAL, class_of, parent_of),
            None
        );
        assert_eq!(
            hwnd_has_chromium_ancestor(CYCLE_A, class_of, parent_of),
            None
        );
        assert_eq!(hwnd_has_chromium_ancestor(0, class_of, parent_of), None);

        // Chain right at MAX_ANCESTOR_DEPTH terminates cleanly; one deeper fails closed.
        let deep_class = |_: u64| Some("Static".to_owned());
        let deep_parent = |h: u64| h.saturating_sub(1);
        assert_eq!(
            hwnd_has_chromium_ancestor(MAX_ANCESTOR_DEPTH as u64, deep_class, deep_parent),
            Some(false)
        );
        assert_eq!(
            hwnd_has_chromium_ancestor((MAX_ANCESTOR_DEPTH + 1) as u64, deep_class, deep_parent),
            None
        );
    }

    #[test]
    fn classify_focused_hwnds_applies_fail_closed_precedence() {
        assert_eq!(
            classify_focused_hwnds(&[], &[], OPUS_APP, class_of, parent_of),
            HybridFocus::None
        );
        assert_eq!(
            classify_focused_hwnds(&[WPS_DOC], &[], 0, class_of, parent_of),
            HybridFocus::Unknown
        );
        assert_eq!(
            classify_focused_hwnds(&[OPUS_APP], &[], OPUS_APP, class_of, parent_of),
            HybridFocus::Native
        );
        assert_eq!(
            classify_focused_hwnds(&[WPS_DOC], &[], OPUS_APP, class_of, parent_of),
            HybridFocus::Native
        );
        assert_eq!(
            classify_focused_hwnds(&[CHROME_RENDER], &[], OPUS_APP, class_of, parent_of),
            HybridFocus::Chromium
        );
        // Chromium beats Native and Unknown when multiple UI threads retain focus.
        assert_eq!(
            classify_focused_hwnds(
                &[WPS_DOC, CHROME_WIDGET_0],
                &[],
                OPUS_APP,
                class_of,
                parent_of,
            ),
            HybridFocus::Chromium
        );
        assert_eq!(
            classify_focused_hwnds(
                &[UNREADABLE, CEF_BROWSER],
                &[],
                OPUS_APP,
                class_of,
                parent_of,
            ),
            HybridFocus::Chromium
        );
        // Unknown beats Native when any focused HWND cannot be verified.
        assert_eq!(
            classify_focused_hwnds(&[WPS_DOC, UNREADABLE], &[], OPUS_APP, class_of, parent_of),
            HybridFocus::Unknown
        );
        assert_eq!(
            classify_focused_hwnds(&[WPS_DOC, DETACHED], &[], OPUS_APP, class_of, parent_of),
            HybridFocus::Unknown
        );
    }

    #[test]
    fn classify_focused_hwnds_catches_external_chromium_popups_and_ignores_native_siblings() {
        // Owned Chromium/CEF popups are not IsChild descendants of the frame,
        // so they arrive via focused_external and must fail closed to Chromium.
        for popup in [
            CHROME_POPUP,
            CHROME_POPUP_RENDER,
            CHROME_POPUP_D3D,
            CEF_POPUP,
        ] {
            assert_eq!(
                classify_focused_hwnds(&[], &[popup], OPUS_APP, class_of, parent_of),
                HybridFocus::Chromium,
                "0x{popup:x}"
            );
            assert_eq!(
                classify_focused_hwnds(&[WPS_DOC], &[popup], OPUS_APP, class_of, parent_of),
                HybridFocus::Chromium,
                "0x{popup:x}"
            );
        }
        // External Chromium popup also beats Unknown from either slice.
        assert_eq!(
            classify_focused_hwnds(
                &[UNREADABLE],
                &[CHROME_POPUP],
                OPUS_APP,
                class_of,
                parent_of,
            ),
            HybridFocus::Chromium
        );
        assert_eq!(
            classify_focused_hwnds(
                &[],
                &[UNREADABLE_EXTERNAL, CHROME_POPUP_D3D],
                OPUS_APP,
                class_of,
                parent_of,
            ),
            HybridFocus::Chromium
        );
        // Readable native sibling windows do not count as focus inside owner,
        // and do not mask native focus inside owner on another thread.
        assert_eq!(
            classify_focused_hwnds(&[], &[SIBLING_EDIT], OPUS_APP, class_of, parent_of),
            HybridFocus::None
        );
        assert_eq!(
            classify_focused_hwnds(&[WPS_DOC], &[SIBLING_EDIT], OPUS_APP, class_of, parent_of),
            HybridFocus::Native
        );
        // Unreadable, cyclic, or null external focused HWNDs fail closed to Unknown.
        for bad in [UNREADABLE_EXTERNAL, CYCLE_A, 0] {
            assert_eq!(
                classify_focused_hwnds(&[], &[bad], OPUS_APP, class_of, parent_of),
                HybridFocus::Unknown,
                "0x{bad:x}"
            );
            assert_eq!(
                classify_focused_hwnds(&[WPS_DOC], &[bad], OPUS_APP, class_of, parent_of),
                HybridFocus::Unknown,
                "0x{bad:x}"
            );
        }
    }

    #[test]
    fn pure_chromium_toplevel_drops_every_event_kind_without_probing() {
        assert!(is_chromium_window_class("Chrome_WidgetWin_1"));
        for kind in ALL_KINDS {
            let decision = chromium_delivery_decision(
                kind,
                true,
                || panic!("top-level Chromium must not scan descendants for {kind:?}"),
                || panic!("top-level Chromium must not probe focus for {kind:?}"),
            );
            assert_eq!(decision, HybridEventDecision::Drop, "{kind:?}");
        }
    }

    #[test]
    fn plain_native_window_defers_to_host_without_probing_focus() {
        assert!(!is_chromium_window_class("OpusApp"));
        for kind in ALL_KINDS {
            let decision = chromium_delivery_decision(
                kind,
                false,
                || false,
                || panic!("plain native window must not probe focus for {kind:?}"),
            );
            assert_eq!(decision, HybridEventDecision::DeferToHost, "{kind:?}");
        }
    }

    #[test]
    fn hybrid_native_window_preserves_pointer_and_text_rules_and_gates_key_combo_on_focus() {
        for kind in [EventKind::MouseMove, EventKind::MouseScroll] {
            let decision = chromium_delivery_decision(
                kind,
                false,
                || true,
                || panic!("{kind:?} must not probe focus"),
            );
            assert_eq!(decision, HybridEventDecision::Drop, "{kind:?}");
        }
        for kind in [
            EventKind::MouseClick,
            EventKind::Keystroke,
            EventKind::TextInput,
        ] {
            let decision = chromium_delivery_decision(
                kind,
                false,
                || true,
                || panic!("{kind:?} must not probe focus"),
            );
            assert_eq!(decision, HybridEventDecision::Allow, "{kind:?}");
        }

        // KeyCombo defers to the host toolkit only when focus is confirmed native.
        assert_eq!(
            chromium_delivery_decision(EventKind::KeyCombo, false, || true, || HybridFocus::Native),
            HybridEventDecision::DeferToHost
        );
        for focus in [
            HybridFocus::Chromium,
            HybridFocus::None,
            HybridFocus::Unknown,
        ] {
            assert_eq!(
                chromium_delivery_decision(EventKind::KeyCombo, false, || true, || focus),
                HybridEventDecision::Drop,
                "{focus:?}"
            );
        }
    }

    #[test]
    fn menu_shortcut_allows_hybrid_native_and_unfocused_windows_and_blocks_chromium_focus() {
        // Pure Chromium top-level is always blocked.
        assert!(chromium_blocks_menu_shortcut(
            true,
            || panic!("must not scan descendants for top-level Chromium"),
            || panic!("must not probe focus for top-level Chromium"),
        ));
        // Plain native window is never blocked here and does not probe focus.
        assert!(!chromium_blocks_menu_shortcut(
            false,
            || false,
            || panic!("must not probe focus without Chromium descendants"),
        ));
        // Hybrid native window: native focus or inactive background (None) may
        // attempt the window's own classic HMENU route.
        assert!(!chromium_blocks_menu_shortcut(
            false,
            || true,
            || HybridFocus::Native
        ));
        assert!(!chromium_blocks_menu_shortcut(
            false,
            || true,
            || HybridFocus::None
        ));
        // Focus inside Chromium or unreadable focus blocks fail-closed.
        assert!(chromium_blocks_menu_shortcut(
            false,
            || true,
            || HybridFocus::Chromium
        ));
        assert!(chromium_blocks_menu_shortcut(
            false,
            || true,
            || HybridFocus::Unknown
        ));
    }

    #[test]
    fn element_targets_chromium_fails_closed_on_web_content_or_missing_ancestry() {
        assert!(element_targets_chromium(true, Some(false)));
        assert!(element_targets_chromium(true, None));
        assert!(element_targets_chromium(false, Some(true)));
        assert!(element_targets_chromium(false, None));
        assert!(!element_targets_chromium(false, Some(false)));
    }

    #[test]
    fn event_kind_names_match_protocol_strings() {
        assert_eq!(EventKind::MouseClick.name(), "mouse_click");
        assert_eq!(EventKind::MouseMove.name(), "mouse_move");
        assert_eq!(EventKind::MouseScroll.name(), "mouse_scroll");
        assert_eq!(EventKind::Keystroke.name(), "keystroke");
        assert_eq!(EventKind::KeyCombo.name(), "key_combo");
        assert_eq!(EventKind::TextInput.name(), "text_input");
    }
}
