// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Which posted input a window drops while `PostMessage` still reports success.
//! Background delivery refuses that input instead of claiming it landed.

pub(crate) use crate::hybrid_chromium::Event;
use crate::hybrid_chromium::HybridEventDecision;
use cua_driver_core::{
    background_input::Aimed,
    os::{Refusal, RefusalCode},
};
use windows::Win32::{
    Foundation::HWND,
    UI::WindowsAndMessaging::{
        GetAncestor, GetClassNameW, GetForegroundWindow, GetWindowThreadProcessId, IsIconic,
        IsWindowVisible, GA_ROOT,
    },
};

/// Whether the target's input stack is known to drop this kind of posted event.
fn would_be_silently_dropped(hwnd: u64, kind: Event) -> bool {
    // Chromium top-level frames require SendInput-queue origin for all pointer
    // and keyboard events (#1623). Hybrid native windows (such as Office/Win32/
    // WPF frames embedding CEF or WebView2 children) retain the existing drag/
    // wheel drop and click/keystroke/text allow rules; for KeyCombo they defer
    // to the host window's own toolkit policy (including
    // `posted_modifiers_are_ignored` below) when focus is confirmed native, and
    // fail closed otherwise (#9183).
    match crate::hybrid_chromium::chromium_delivery_decision(
        kind,
        crate::input::is_chromium_target_window(hwnd),
        || crate::input::has_chromium_descendant(hwnd),
        || crate::input::keyboard::probe_hybrid_focus(hwnd),
    ) {
        HybridEventDecision::Drop => return true,
        HybridEventDecision::Allow => return false,
        HybridEventDecision::DeferToHost => {}
    }
    if is_wpf_target_window(hwnd) {
        // WPF ignores posted pointer messages unless the live system cursor is
        // over the window. Its InputManager also ignores posted key messages
        // while another native window owns foreground, and even when WPF is
        // foreground, posted modifier keys never update GetKeyState (#7711), so
        // a posted KeyCombo would land as a bare character. PostMessage still
        // returns success, so these routes need an honest refusal.
        //
        // Do not classify WM_VSCROLL/WM_HSCROLL here: the scroll tool posts the
        // scrollbar messages directly to the top-level HWND, and WPF hosts that
        // explicitly handle those messages (including our harness hook) can
        // consume them without a foreground swap.
        return wpf_drops_event(kind, target_is_foreground(hwnd));
    }
    if is_tk_target_window(hwnd) {
        // Tk derives button transitions from GetKeyState rather than trusting
        // a posted WM_*BUTTON message. PostMessage therefore reports success
        // without producing a Tk ButtonPress, just as posted key messages can
        // be accepted without reaching the focused widget.
        return tk_drops_event(kind);
    }
    // NB: WinUI3 (`WinUIDesktopWin32WindowClass`) is deliberately NOT flagged
    // here. It looks WPF-like, but its composition input-site does NOT consume
    // the synthetic pen/touch the way WPF's stylus stack does — routing WinUI3
    // background clicks through the coordinate injector neither lands double/
    // right-click NOR preserves the no-foreground contract (measured: it
    // regressed ax-bg from 0/8 to 8/8 stolen). Driving WinUI3 double/right-click
    // in the background needs a WinUI3-specific input path (composition input-
    // site target), tracked separately; single left-click already works via UIA
    // Invoke and the contract holds.
    if is_gtk_target_window(hwnd) {
        // Conservative flag for GTK: button widgets ignore PostMessage
        // clicks, drawing-area widgets accept them. We cannot distinguish
        // at the HWND level (single HWND for the whole GTK window) so we
        // flag mouse clicks broadly. Canvas-style drag works in practice.
        // GDK reads modifier state from the thread keyboard state, so a posted
        // chord arrives without its modifiers like any other Win32 target.
        return matches!(kind, Event::Click) || posted_modifiers_are_ignored(kind);
    }
    if is_vcl_target_window(hwnd) {
        // VCL (LibreOffice / OpenOffice family) routes accelerator keys
        // through TranslateAccelerator, which reads `GetKeyState`.
        // PostMessage(WM_KEYDOWN) delivers the key but does NOT update
        // GetKeyState, so single-key dialog accelerators (Y/N for
        // confirmations, Esc / Enter / Tab) and modifier combos (Ctrl+S,
        // Alt+F4) silently fail. Plain WM_CHAR text input through the
        // document widgets still works (verified end-to-end against
        // Writer's main editing area).
        return matches!(kind, Event::Key | Event::KeyCombo);
    }
    // Every other Win32 target (classic Edit / RichEdit, dialogs, Notepad,
    // WinForms, Qt, ...) reads modifiers through GetKeyState or
    // TranslateAccelerator. A posted WM_KEYDOWN(VK_CONTROL) does not update
    // that state, so Ctrl+Z arrives as a bare `z` and is typed into the
    // document while PostMessage reports success (#7711).
    posted_modifiers_are_ignored(kind)
}

/// Run the synchronous Win32 delivery-drop check and (when
/// `check_element_target` is true) hybrid-Chromium element-ancestry probe off
/// the async executor. Fails closed (`true`) if the blocking task does not
/// finish.
pub(crate) async fn background_key_would_be_dropped(
    hwnd: u64,
    kind: Event,
    check_element_target: bool,
    admitted: Option<&crate::uia::snapshot::RetainedElement>,
) -> bool {
    let admitted = admitted.filter(|_| check_element_target).cloned();
    cua_driver_core::desktop_state::spawn_blocking(move || {
        !posted_input_reaches(hwnd, kind)
            || (check_element_target
                && hybrid_element_targets_chromium_sync(hwnd, admitted.as_ref()))
    })
    .await
    .unwrap_or(true)
}

/// Return true when a background `KeyCombo` addressed via `element_token`
/// inside a hybrid native/Chromium window targets Chromium/web content (or
/// when its HWND ancestry cannot be verified, fail-closed).
fn hybrid_element_targets_chromium_sync(
    hwnd: u64,
    admitted: Option<&crate::uia::snapshot::RetainedElement>,
) -> bool {
    crate::input::has_chromium_descendant(hwnd)
        && admitted.is_none_or(|element| {
            let in_chromium = (!element.in_web_content)
                .then(|| element.nearest_native_window_handle())
                .flatten()
                .and_then(|target| crate::input::keyboard::hwnd_in_chromium_ancestry(target, hwnd));
            crate::hybrid_chromium::element_targets_chromium(element.in_web_content, in_chromium)
        })
}

/// A posted modifier key never reaches `GetKeyState`, so a background chord
/// lands as its bare key on any target not proven to read modifiers from the
/// message itself. Refuse it rather than type the wrong key.
fn posted_modifiers_are_ignored(kind: Event) -> bool {
    matches!(kind, Event::KeyCombo)
}

fn wpf_drops_event(kind: Event, target_is_foreground: bool) -> bool {
    matches!(kind, Event::Click | Event::Drag)
        || posted_modifiers_are_ignored(kind)
        || (!target_is_foreground && matches!(kind, Event::Key))
}

fn tk_drops_event(kind: Event) -> bool {
    matches!(
        kind,
        Event::Click | Event::Key | Event::KeyCombo | Event::Text
    )
}

fn target_is_foreground(hwnd: u64) -> bool {
    if hwnd == 0 {
        return false;
    }
    unsafe {
        let target = GetAncestor(HWND(hwnd as *mut _), GA_ROOT);
        let foreground = GetForegroundWindow();
        let foreground_root = GetAncestor(foreground, GA_ROOT);
        !target.0.is_null() && target == foreground_root
    }
}

/// Detect LibreOffice / OpenOffice (VCL framework) windows.
///
/// VCL on Windows registers window classes with a `SAL` prefix (StarOffice's
/// "Service Abstraction Layer"): `SALFRAME` (top-level), `SALSUBFRAME`
/// (dialogs / popups), `SALOBJECT` (embedded), `SALMENU` (menu host),
/// `SALTMPSUBFRAME` (transient). The `SAL` prefix is unique enough to
/// match by leading characters.
pub(crate) fn is_vcl_target_window(hwnd: u64) -> bool {
    read_class_name(hwnd).starts_with("SAL")
}

/// Detect WPF top-level windows: an HWND of class `HwndWrapper[<module>;;<guid>]`
/// hosts the visual tree. WPF TextBoxes consume only keyboard input routed
/// through WPF's input manager, so a posted `WM_CHAR` is silently dropped.
pub(crate) fn is_wpf_target_window(hwnd: u64) -> bool {
    read_class_name(hwnd).starts_with("HwndWrapper")
}

/// Detect Tk/Tkinter top-level windows. Tk registers this stable class name
/// for its root and child toplevels on Windows.
pub(crate) fn is_tk_target_window(hwnd: u64) -> bool {
    is_tk_class_name(&read_class_name(hwnd))
}

fn is_tk_class_name(class: &str) -> bool {
    class == "TkTopLevel" || class.starts_with("TkTopLevel.")
}

/// Detect WinUI3 / Windows-App-SDK desktop top-level windows. The frame is a
/// Win32 HWND of class `WinUIDesktopWin32WindowClass`, but — unlike WPF — that
/// frame does NOT host the visual tree or consume pointer input. The XAML
/// content renders into a child *content island* (DirectComposition / a
/// `Microsoft.UI.Content.DesktopChildSiteBridge` HWND) whose input stack only
/// processes real pointer input off the system input queue — it ignores both
/// posted `WM_*BUTTON` messages AND the synthetic pen/touch injector (the
/// latter additionally click-activates the frame: measured 8/8 foreground
/// steals). The only background-safe actuator that lands on a WinUI3 element is
/// a UIA pattern call (see `uia::click::multi_invoke`), which has no
/// right-click or drag analogue.
pub(crate) fn is_winui3_target_window(hwnd: u64) -> bool {
    read_class_name(hwnd) == "WinUIDesktopWin32WindowClass"
}

/// Strictly match versioned Qt top-level window classes of the form
/// `Qt<one or more ASCII digits>QWindowIcon` (for example `Qt6112QWindowIcon`).
pub(crate) fn is_qt_window_icon_class(class_name: &str) -> bool {
    class_name
        .strip_prefix("Qt")
        .and_then(|rest| rest.strip_suffix("QWindowIcon"))
        .is_some_and(|version| {
            !version.is_empty() && version.bytes().all(|byte| byte.is_ascii_digit())
        })
}

/// Return true for native Qt top-level windows without an embedded
/// Chromium / `QWebEngineView` descendant. Windows hosting Chromium keep the
/// existing Chromium delivery path.
pub(crate) fn is_qt_native_window(hwnd: u64) -> bool {
    is_qt_window_icon_class(&read_class_name(hwnd)) && !crate::input::has_chromium_descendant(hwnd)
}

/// Detect GTK/GDK top-level windows.
///
/// GTK 3 on Windows uses class `gdkWindowToplevel`; GTK 4 uses
/// `gdkSurfaceToplevel`. Match by prefix in case future GTK versions
/// append a suffix the way Chromium does (`Chrome_WidgetWin_0` /
/// `Chrome_WidgetWin_1`).
pub(crate) fn is_gtk_target_window(hwnd: u64) -> bool {
    let class = read_class_name(hwnd);
    class.starts_with("gdkWindow") || class.starts_with("gdkSurface")
}

/// Read a window's class name into an owned String. Best-effort; returns
/// `"<unknown>"` on any failure so it can drop straight into a diagnostic.
pub(crate) fn read_class_name(hwnd: u64) -> String {
    if hwnd == 0 {
        return "<unknown>".into();
    }
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(HWND(hwnd as *mut _), &mut buf) };
    if n <= 0 {
        return "<unknown>".into();
    }
    String::from_utf16_lossy(&buf[..n as usize])
}

/// Whether input posted to this window reaches what reads it.
pub(crate) fn posted_input_reaches(hwnd: u64, event: Event) -> bool {
    Aimed::Posted.reaches(|| would_be_silently_dropped(hwnd, event))
}

/// This surface drops background input of this kind.
pub(crate) fn dropped(hwnd: u64, event: Event) -> Refusal {
    let what = match event {
        Event::Click => "posted clicks",
        Event::Scroll => "posted wheel turns",
        Event::Drag => "posted drags",
        Event::Key => "posted keys",
        Event::KeyCombo => "the modifiers of posted key chords",
        Event::Text => "posted characters",
    };
    Refusal::background(format!("{} drops {what}", read_class_name(hwnd)))
}

/// Background input that was not sent, in the words of who found out.
pub(crate) fn undelivered(error: anyhow::Error) -> Refusal {
    error
        .downcast()
        .unwrap_or_else(|cause| Refusal::background(cause.to_string()))
}

/// Returns true when `hwnd`'s top-level window is a Chromium/Electron frame
/// (`Chrome_WidgetWin_*` / `CefBrowser*`) that is hidden, minimized, cloaked,
/// off every display monitor, or has all 5 `WindowFromPoint` samples landing on
/// other windows.
///
/// This is a 5-point `WindowFromPoint` sampling heuristic (reusing
/// `capture::sample_window_visibility`) rather than full z-order region
/// subtraction. Windows whose owning process was started with
/// `--disable-features=CalculateNativeWinOcclusion` (as `launch_app` does) keep
/// rendering and accepting UIA writes while covered, so they are exempt.
/// Erring toward occluded is safe because no input is sent and the caller is
/// told to uncover the window.
pub(crate) fn chromium_window_is_occluded(hwnd: u64) -> bool {
    if hwnd == 0 {
        return false;
    }
    let h = HWND(hwnd as *mut _);
    let root = unsafe { GetAncestor(h, GA_ROOT) };
    let root = if root.0.is_null() { h } else { root };
    if !crate::input::is_chromium_target_window(root.0 as u64) {
        return false;
    }
    let occluded = !unsafe { IsWindowVisible(root) }.as_bool()
        || unsafe { IsIconic(root) }.as_bool()
        || crate::win32::windows::window_is_cloaked(root) == Some(true)
        || unsafe { crate::capture::sample_window_visibility(root) }
            .is_some_and(|(exposed, _)| exposed == 0);
    occluded && !window_process_disables_native_occlusion(root)
}

fn window_process_disables_native_occlusion(root: HWND) -> bool {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(root, Some(&mut pid)) };
    pid != 0
        && crate::win32::apps::process_arguments(pid)
            .is_some_and(|args| args_disable_native_occlusion(&args))
}

fn args_disable_native_occlusion(args: &[String]) -> bool {
    args.iter()
        .filter_map(|arg| arg.strip_prefix("--disable-features="))
        .flat_map(|features| features.split(','))
        .any(|feature| feature.trim() == "CalculateNativeWinOcclusion")
}

/// Chromium drops an accessibility write to a window nobody can see. The
/// foreground does not uncover it, so it is not offered.
pub(crate) fn chromium_occluded(hwnd: u64) -> Refusal {
    let class = read_class_name(hwnd);
    Refusal::new(
        RefusalCode::TargetOccluded,
        format!("{class} is covered, minimized or off screen, so Chromium drops the write"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qt_window_icon_class_matches_strict_versioned_pattern_only() {
        assert!(is_qt_window_icon_class("Qt6112QWindowIcon"));
        assert!(is_qt_window_icon_class("Qt5152QWindowIcon"));
        assert!(is_qt_window_icon_class("Qt6QWindowIcon"));
        for invalid in [
            "",
            "QtQWindowIcon",
            "QtfooQWindowIcon",
            "Qt6.11QWindowIcon",
            "Qt6112QWindow",
            "Qt6112QWindowIconExtra",
            "PrefixQt6112QWindowIcon",
            "Qt\u{FF16}\u{FF11}\u{FF11}\u{FF12}QWindowIcon",
            "Chrome_WidgetWin_1",
            "HwndWrapper[app]",
        ] {
            assert!(
                !is_qt_window_icon_class(invalid),
                "should reject {invalid:?}"
            );
        }
    }

    #[test]
    fn native_occlusion_exemption_requires_the_exact_disabled_feature() {
        let disabled =
            |arg: &str| args_disable_native_occlusion(&["chrome.exe".into(), arg.into()]);
        assert!(disabled("--disable-features=CalculateNativeWinOcclusion"));
        assert!(disabled(
            "--disable-features=Foo,CalculateNativeWinOcclusion"
        ));
        assert!(disabled(
            "--disable-features=Foo, CalculateNativeWinOcclusion"
        ));
        assert!(!disabled("--no-first-run"));
        assert!(!disabled(
            "--disable-features=CalculateNativeWinOcclusionV2"
        ));
        assert!(!disabled("--enable-features=CalculateNativeWinOcclusion"));
    }

    #[test]
    fn detects_tk_toplevel_classes_without_matching_unrelated_windows() {
        assert!(is_tk_class_name("TkTopLevel"));
        assert!(is_tk_class_name("TkTopLevel.1"));
        assert!(!is_tk_class_name("TkChild"));
        assert!(!is_tk_class_name("Chrome_WidgetWin_1"));
    }

    #[test]
    fn wpf_refuses_posted_pointer_and_keyboard_events() {
        assert!(wpf_drops_event(Event::Click, true));
        assert!(wpf_drops_event(Event::Drag, true));
        assert!(wpf_drops_event(Event::Key, false));
        assert!(wpf_drops_event(Event::KeyCombo, false));
        assert!(!wpf_drops_event(Event::Key, true));
        assert!(wpf_drops_event(Event::KeyCombo, true));
        assert!(!wpf_drops_event(Event::Text, false));
        assert!(!wpf_drops_event(Event::Scroll, false));
    }

    #[test]
    fn foreground_hybrid_wpf_with_native_focus_drops_key_combo() {
        // Hybrid WPF + WebView2/CEF defers to the WPF host policy when focus is
        // confirmed native; even while foreground, raw posted KeyCombo must be
        // refused so modifiers never drop and type a bare character (#7711).
        let decision = crate::hybrid_chromium::chromium_delivery_decision(
            Event::KeyCombo,
            false,
            || true,
            || crate::hybrid_chromium::HybridFocus::Native,
        );
        assert_eq!(decision, HybridEventDecision::DeferToHost);
        let dropped = match decision {
            HybridEventDecision::Drop => true,
            HybridEventDecision::Allow => false,
            HybridEventDecision::DeferToHost => wpf_drops_event(Event::KeyCombo, true),
        };
        assert!(dropped);
    }

    #[test]
    fn tk_refuses_posted_clicks_and_keyboard_events() {
        assert!(tk_drops_event(Event::Click));
        assert!(tk_drops_event(Event::Key));
        assert!(tk_drops_event(Event::KeyCombo));
        assert!(tk_drops_event(Event::Text));
        assert!(!tk_drops_event(Event::Drag));
        assert!(!tk_drops_event(Event::Scroll));
    }
}
