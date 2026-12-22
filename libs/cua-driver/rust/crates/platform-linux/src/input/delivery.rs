// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Delivery evidence and refusal policy for Linux input. The shared
//! planner admits a named background route or loans foreground focus.
//! Compositor-focused input, including libei, needs a foreground permit
//! for a window-targeted request. No refusal escalates the caller's mode.

use crate::interaction::facts::{Embedder, Toolkit};
use crate::interaction::{Admitted, Gesture, WindowInputRoute};
use cua_driver_core::protocol::ToolResult;
use serde_json::{json, Value};

/// The shared per-call delivery mode; see [`cua_driver_core::delivery`].
pub use cua_driver_core::delivery::DeliveryMode;

pub(crate) fn is_modifier(k: &str) -> bool {
    matches!(
        k.to_lowercase().as_str(),
        "ctrl"
            | "control"
            | "shift"
            | "alt"
            | "super"
            | "meta"
            | "cmd"
            | "command"
            | "win"
            | "windows"
    )
}

pub(crate) fn background_keyboard_refusal(atspi_ok: bool) -> ToolResult {
    let mut refusal = background_unavailable_error(BackgroundUnavailable::FocusedInputOnly);
    let bus = crate::health_report::START_ATSPI_BUS_HINT;
    let hint = format!("AT-SPI is unavailable. {bus} Or use delivery_mode \"foreground\".");
    refusal
        .content
        .extend((!atspi_ok).then(|| cua_driver_core::protocol::Content::text(hint)));
    if !crate::session::is_wayland() && !crate::input::uinput_accessible() {
        with_uinput_hint(refusal)
    } else {
        refusal
    }
}

pub(crate) fn atspi_up() -> bool {
    std::thread::spawn(crate::health_report::probe_a11y_bus)
        .join()
        .unwrap_or(false)
}

#[cfg(test)]
#[test]
fn background_keyboard_refusal_names_missing_atspi_bus() {
    let plain = background_unavailable_error(BackgroundUnavailable::FocusedInputOnly);
    let text = |refusal: &ToolResult| -> String {
        refusal
            .content
            .iter()
            .filter_map(|content| match content {
                cua_driver_core::protocol::Content::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    };
    let (missing, reachable) = (
        background_keyboard_refusal(false),
        background_keyboard_refusal(true),
    );
    assert!(
        text(&missing).contains("AT-SPI is unavailable"),
        "{}",
        text(&missing)
    );
    assert!(!text(&reachable).contains("AT-SPI is unavailable"));
    for refusal in [missing, reachable] {
        let structured = refusal.structured_content.unwrap();
        let expected = plain.structured_content.as_ref().unwrap();
        assert_eq!(structured["code"], expected["code"]);
        assert_eq!(structured["escalation"], expected["escalation"]);
    }
}

/// The same gesture can be addressed to the toplevel or a control. A
/// verified GTK3 drag uses a device-specific XTEST slave, never XSendEvent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClientTarget {
    Window,
    Child,
    Gtk3Drag,
}

impl Admitted {
    /// Refuse known silent drops before sending anything. Foreground and
    /// targeted compositor routes do not depend on X11 synthetic events.
    pub(crate) fn client_refusal(self, pid: u32, target: ClientTarget) -> Option<ToolResult> {
        let gesture = self.background_gesture()?;
        if self.injected() || (self.isolated() && target != ClientTarget::Child) {
            return None;
        }
        let mpx = !self.is_native() && super::real_pointer_input_available();
        let embedder = Embedder::observe(pid);
        let toolkit = if !mpx && matches!(gesture, Gesture::Drag | Gesture::Scroll | Gesture::Key) {
            Toolkit::observe(pid)
        } else {
            Toolkit::default()
        };
        let reason = client_refusal(gesture, target, mpx, embedder, toolkit)?;
        if matches!(reason, BackgroundUnavailable::FocusedInputOnly) && toolkit.gtk {
            return Some(background_keyboard_refusal(atspi_up()));
        }
        Some(background_unavailable_error(reason))
    }

    /// An inactive Qt window drops synthetic QShortcut / QAction chords.
    /// Shift alone changes the character, so plain typing is unaffected.
    pub(crate) fn shortcut_refusal(
        self,
        pid: u32,
        xid: u64,
        modifiers: &[String],
    ) -> Option<ToolResult> {
        (self.route == WindowInputRoute::X11Background
            && !super::real_keyboard_input_available()
            && Toolkit::observe(pid).qt
            && shortcut_needs_focus(
                modifiers,
                crate::x11::active_window().map(|active| active == xid),
            ))
        .then(|| background_unavailable_error(BackgroundUnavailable::QtInactiveWindowShortcut))
    }
}

fn client_refusal(
    gesture: Gesture,
    target: ClientTarget,
    mpx: bool,
    embedder: Embedder,
    toolkit: Toolkit,
) -> Option<BackgroundUnavailable> {
    use BackgroundUnavailable::*;
    let webkit = embedder == Embedder::WebKit;
    if !mpx && embedder == Embedder::Chromium {
        return Some(ChromiumInput);
    }
    match gesture {
        Gesture::Key if webkit || (!mpx && toolkit.gtk) => Some(FocusedInputOnly),
        Gesture::Text if webkit && target == ClientTarget::Child => Some(FocusedInputOnly),
        Gesture::Scroll | Gesture::Drag if !mpx && webkit => Some(WebKitSyntheticInput),
        Gesture::Drag if target == ClientTarget::Gtk3Drag => None,
        Gesture::Scroll | Gesture::Drag if !mpx && toolkit.drops_synthetic_pointer() => {
            Some(SyntheticPointerDropped)
        }
        _ => None,
    }
}

fn shortcut_needs_focus(modifiers: &[String], active: Option<bool>) -> bool {
    active != Some(true)
        && modifiers
            .iter()
            .any(|key| is_modifier(key) && !key.eq_ignore_ascii_case("shift"))
}

#[cfg(test)]
#[test]
fn synthetic_delivery_rejects_silent_drops_before_dispatch() {
    use BackgroundUnavailable::*;
    use ClientTarget::*;
    use Embedder::*;
    let qt = Toolkit::from_maps("libQt6Gui.so.6");
    let gtk = Toolkit::from_maps("libgtk-3.so.0");
    for marker in [
        "libQt5Gui.so.5",
        "libQt6Gui.so.6",
        "libgtk-3.so.0",
        "libgtk-4.so",
        "libmergedlo.so",
        "libvcl.so",
    ] {
        let toolkit = Toolkit::from_maps(marker);
        for gesture in [Gesture::Drag, Gesture::Scroll] {
            assert!(
                matches!(
                    client_refusal(gesture, Window, false, Other, toolkit),
                    Some(SyntheticPointerDropped)
                ),
                "{marker}"
            );
            assert!(client_refusal(gesture, Window, true, Other, toolkit).is_none());
        }
    }
    assert!(client_refusal(Gesture::Drag, Gtk3Drag, false, Other, gtk).is_none());
    assert!(matches!(
        client_refusal(Gesture::Scroll, Window, false, WebKit, gtk),
        Some(WebKitSyntheticInput)
    ));
    assert!(matches!(
        client_refusal(Gesture::Text, Child, false, WebKit, gtk),
        Some(FocusedInputOnly)
    ));
    assert!(client_refusal(Gesture::Text, Window, false, WebKit, gtk).is_none());
    assert!(matches!(
        client_refusal(Gesture::Key, Window, false, Other, gtk),
        Some(FocusedInputOnly)
    ));
    assert!(client_refusal(Gesture::Key, Window, false, Other, qt).is_none());
    for gesture in [
        Gesture::Click {
            button: 1,
            count: 2,
        },
        Gesture::Drag,
        Gesture::Key,
        Gesture::Text,
        Gesture::Scroll,
    ] {
        assert!(matches!(
            client_refusal(gesture, Window, false, Chromium, gtk),
            Some(ChromiumInput)
        ));
        assert!(client_refusal(gesture, Window, true, Chromium, gtk).is_none());
    }
    for modifier in ["ctrl", "alt", "super", "Control", "meta"] {
        let keys = [modifier.to_string()];
        assert!(shortcut_needs_focus(&keys, None));
        assert!(shortcut_needs_focus(&keys, Some(false)));
        assert!(!shortcut_needs_focus(&keys, Some(true)));
    }
    assert!(!shortcut_needs_focus(&["shift".into()], Some(false)));
    assert!(!shortcut_needs_focus(&[], Some(false)));
}

/// JSON-schema fragment for the `delivery_mode` field. Include this in every
/// input tool's `input_schema.properties.delivery_mode`. Two modes, matching
/// the macOS / Windows surface.
pub fn delivery_mode_schema() -> Value {
    // Source the SHAPE (`type` + `enum`) from the shared canon so it can't drift
    // from macOS / Windows, while keeping the Linux-specific Wayland/X11 prose
    // (the gate compares shape only — descriptions may vary per platform). The
    // `default` advertisement is additive on top of the canon shape.
    let mut v = cua_driver_core::tool_schema::delivery_mode_schema_with(
        "Omit for preferred background. Explicit background never activates a window and refuses \
                unavailable delivery. Shared Wayland window input requires foreground. Foreground can activate \
                the target. Keys, typing and ordinary single clicks attempt focus restoration. Right clicks and \
                set_value can leave focus on the target. Double clicks, drags and scrolls usually leave focus on \
                native Wayland except on niri.",
    );
    v["default"] = serde_json::json!("background");
    v
}

/// How a background pointer action was delivered on X11, with the cheap
/// post-checks the real-pointer route can make.
#[derive(Debug)]
pub(crate) enum PointerRoute {
    /// Real button events from the session's MPX virtual master pointer.
    Mpx(crate::input::PointerEffect),
    /// A background pixel click resolved to an accessible under the point and
    /// fired its action (or selected it through its container).
    Atspi(crate::atspi::AtPointHit),
    /// Target-addressed synthetic `XSendEvent` (core-only toolkits).
    Synthetic,
    /// Activated the window first and used XTest (delivery_mode=foreground);
    /// the pid whose open menu kept the target focused.
    Foreground { menu_open: Option<u32> },
}

impl PointerRoute {
    pub(crate) fn transport(&self) -> cua_driver_core::action_record::ActionTransport {
        use cua_driver_core::action_record::ActionTransport::*;
        match self {
            Self::Mpx(_) => LinuxX11MpxUinput,
            Self::Atspi(_) => LinuxAtSpiAction,
            Self::Synthetic => LinuxXSendEvent,
            Self::Foreground { .. } => LinuxXTest,
        }
    }

    pub(crate) fn path(&self) -> &'static str {
        match self {
            Self::Mpx(_) => crate::input::MPX_POINTER_PATH,
            Self::Atspi(_) => "x11_atspi",
            Self::Synthetic => "x11_xsendevent",
            Self::Foreground { .. } => "x11_xtest_fg",
        }
    }

    /// Structured fields shared by click / double_click / right_click / drag:
    /// `path`, `verified`, `effect`, and for the MPX route the post-checks
    /// (`focus_unchanged`, `region_diff_pct`). `verified:true` + `effect:
    /// "landed"` only when the screen around the point visibly reacted.
    pub(crate) fn structured(&self, mode_label: &str) -> Value {
        let mut v = json!({
            "verified": false,
            "effect": "unverifiable",
            "delivery_mode": mode_label,
        });
        v["path"] = json!(self.path());
        if let Self::Atspi(hit) = self {
            v["hit"] = json!({
                "role": hit.role,
                "name": hit.name,
                "action": hit.action,
                "path": hit.path,
            });
            if let Some(selected) = &hit.selected {
                v["selected"] = json!(selected);
            }
            // The read-back of the container's selection state is real
            // accessibility evidence; a fired action is only a native call
            // whose effect the caller still confirms.
            let evidence = if hit.selection_verified {
                v["verified"] = json!(true);
                v["effect"] = json!("confirmed");
                json!({
                    "kind": "accessibility_readback",
                    "detail": hit.describe(),
                })
            } else {
                json!({
                    "kind": "native_api_result",
                    "detail": hit.describe(),
                })
            };
            v["evidence"] = json!([evidence]);
        }
        if let Self::Mpx(effect) = self {
            v["focus_unchanged"] = json!(effect.focus_unchanged);
            v["screen_point"] = json!([effect.x, effect.y]);
            if let Some((wx, wy)) = effect.window_point {
                v["window_point"] = json!([wx, wy]);
            }
            if let Some(pct) = effect.region_diff_pct {
                v["region_diff_pct"] = json!((pct * 100.0).round() / 100.0);
            }
            v["popups_appeared"] = json!(effect.popups_appeared);
            if let Some(popup) = effect.popups.last() {
                v["popup"] = popup.to_json();
            }
            if !effect.popups.is_empty() {
                v["popups"] = json!(effect
                    .popups
                    .iter()
                    .map(|p| p.to_json())
                    .collect::<Vec<_>>());
            }
            // Evidence the action record can publish. A popup (menu, popover,
            // combo list) appearing is a window change the public contract
            // accepts for `effect: confirmed`; a screen-region change is
            // recorded but, per the contract, cannot promote the effect on
            // its own — the text still reports it.
            let mut evidence = Vec::new();
            if effect.popups_appeared > 0 {
                evidence.push(json!({
                    "kind": "window_change",
                    "detail": format!(
                        "{} appeared after the {} at ({}, {}); get_window_state(pid, window_id=<popup window_id>) lists its items",
                        popup_list(&effect.popups),
                        self.path(),
                        effect.x,
                        effect.y
                    ),
                }));
            }
            if let Some(pct) = effect
                .region_diff_pct
                .filter(|pct| *pct >= crate::input::PointerEffect::LANDED_THRESHOLD_PCT)
            {
                evidence.push(json!({
                    "kind": "screenshot_comparison",
                    "detail": format!("{pct:.2}% of the screen region around ({}, {}) changed", effect.x, effect.y),
                }));
            }
            // The background focus guard ran around the press train: report
            // what the application moved and whether it was restored. An own
            // window it opened is a window change the contract publishes.
            if let Some(guard) = &effect.focus_guard {
                for (key, value) in guard.to_json().as_object().into_iter().flatten() {
                    v[key] = value.clone();
                }
                evidence.extend(guard.evidence_item());
            }
            if let Some(foreign) = &effect.foreign_window {
                v["foreign_window"] = foreign.to_json();
                if foreign.changed() {
                    evidence.push(json!({
                        "kind": "window_change",
                        "detail": foreign.describe(),
                    }));
                }
            }
            if let Some(cover) = &effect.retargeted_to {
                v["retargeted_to"] = json!({
                    "window_id": cover.window,
                    "title": cover.title,
                });
                evidence.push(json!({
                    "kind": "window_change",
                    "detail": format!(
                        "the point was under the application's own window {} \"{}\"; the press went to it",
                        cover.window, cover.title
                    ),
                }));
            }
            if !evidence.is_empty() {
                v["evidence"] = json!(evidence);
            }
            if effect.landed() || effect.foreign_window.as_ref().is_some_and(|f| f.changed()) {
                v["verified"] = json!(true);
                v["effect"] = json!("confirmed");
            }
        }
        v
    }

    /// Human-readable tail for the result text.
    pub(crate) fn text_suffix(&self, mode_label: &str) -> String {
        let mut text = self.text_suffix_inner(mode_label);
        if let Self::Foreground { menu_open } = self {
            text.push_str(&crate::input::foreground::menu_open_note(*menu_open));
        }
        if let Self::Mpx(effect) = self {
            if let Some(popup) = effect.popups.last() {
                text.push_str(&format!(
                    " {} opened (popup: window_id={}, bounds x={} y={} {}x{}); call \
                     get_window_state(pid={}, window_id={}) to index its items and click them \
                     by element_token, or click(window_id={}, x, y) with popup-local pixels.",
                    popup.describe(),
                    popup.window,
                    popup.x,
                    popup.y,
                    popup.width,
                    popup.height,
                    popup
                        .pid
                        .map(|p| p.to_string())
                        .unwrap_or_else(|| "<pid>".to_owned()),
                    popup.window,
                    popup.window
                ));
            }
            if let Some(cover) = &effect.retargeted_to {
                text.push_str(&format!(
                    " The point was under this application's own window {} \"{}\" \
                     (retargeted_to), so the press went to that window.",
                    cover.window, cover.title
                ));
            }
            if let Some(foreign) = &effect.foreign_window {
                text.push(' ');
                text.push_str(&foreign.describe());
            }
            if let Some(guard) = &effect.focus_guard {
                text.push_str(&guard.summary());
            }
        }
        text
    }

    fn text_suffix_inner(&self, mode_label: &str) -> String {
        match self {
            Self::Atspi(hit) if hit.selected.is_some() => format!(
                "(delivery_mode={mode_label}, path=x11_atspi); {}{}",
                hit.describe(),
                if hit.selection_verified {
                    " — the item is selected."
                } else {
                    "; confirm with a screenshot."
                }
            ),
            Self::Atspi(hit) => format!(
                "(delivery_mode={mode_label}, path=x11_atspi); {}; dispatched, unconfirmed. Check the image.",
                hit.describe()
            ),
            Self::Mpx(effect) if effect.landed() => format!(
                "(delivery_mode={mode_label}, path={}, focus {}); {}the screen around the \
                 point changed ({:.1}% of the region) — the action landed.",
                crate::input::MPX_POINTER_PATH,
                if effect.focus_unchanged {
                    "untouched"
                } else {
                    "restored"
                },
                if effect.popups_appeared > 0 {
                    format!("{} popup window(s) appeared and ", effect.popups_appeared)
                } else {
                    String::new()
                },
                effect.region_diff_pct.unwrap_or(0.0)
            ),
            Self::Mpx(effect) => format!(
                "(delivery_mode={mode_label}, path={}, focus {}); real button events were \
                 delivered but the screen around the point did not visibly change \
                 ({}) — confirm with a screenshot.",
                crate::input::MPX_POINTER_PATH,
                if effect.focus_unchanged {
                    "untouched"
                } else {
                    "restored"
                },
                effect
                    .region_diff_pct
                    .map(|pct| format!("{pct:.2}% of the region"))
                    .unwrap_or_else(|| "region capture unavailable".to_owned())
            ),
            _ => format!(
                "(delivery_mode={mode_label}, path={}); unconfirmed. Check the image.",
                self.path()
            ),
        }
    }
}

/// `popup window A "x" (..), popup window B (..)` for evidence text.
fn popup_list(popups: &[crate::input::PopupWindow]) -> String {
    if popups.is_empty() {
        return "a popup window".to_owned();
    }
    popups
        .iter()
        .map(crate::input::PopupWindow::describe)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Every pixel action reports the point it resolved, success or refusal, so
/// a coordinate-frame mistake is visible: `window_point` is what the caller
/// passed (window-local pixels after zoom / resize translation),
/// `screen_point` is where that lands on the screen.
pub(crate) fn with_pixel_points(
    mut result: ToolResult,
    screen: Option<(i32, i32)>,
    window: (i32, i32),
) -> ToolResult {
    let mut structured = result
        .structured_content
        .take()
        .unwrap_or_else(|| json!({}));
    structured["window_point"] = json!([window.0, window.1]);
    let mut note = format!(" [window_point=({}, {})", window.0, window.1);
    if let Some((sx, sy)) = screen {
        structured["screen_point"] = json!([sx, sy]);
        note.push_str(&format!(" screen_point=({sx}, {sy})"));
    }
    note.push(']');
    result.structured_content = Some(structured);
    if let Some(cua_driver_core::protocol::Content::Text { text, .. }) = result.content.first_mut()
    {
        text.push_str(&note);
    } else {
        result
            .content
            .push(cua_driver_core::protocol::Content::text(
                note.trim().to_owned(),
            ));
    }
    result
}

/// Why an admitted background route cannot reach the requested client.
#[derive(Copy, Clone, Debug)]
pub enum BackgroundUnavailable {
    /// The menu's items only exist once the menu is open, and opening a
    /// toolkit menu grabs the user's keyboard and pointer for as long as it
    /// stays open: the user's keystrokes would land in the menu instead of in
    /// their own window (trycua/cua#7371).
    MenuOpenGrabsKeyboard,
    /// X11/Chromium does not accept synthetic pointer or keyboard input
    /// addressed to an unfocused window without briefly moving focus, which
    /// background delivery forbids.
    ChromiumInput,
    /// An XInput2 toolkit (GTK, Qt, LibreOffice VCL) discards synthetic
    /// XSendEvent pointer input, and this X server has no real
    /// target-addressed pointer backend (Xvfb / Xtigervnc cannot hot-add the
    /// agent's uinput pointer), so a wheel or button event would be lost
    /// (trycua/cua#7369).
    SyntheticPointerDropped,
    /// The remaining backend can only inject into the globally focused widget.
    FocusedInputOnly,
    /// WebKitGTK rejects synthetic XSendEvent input and no real target-addressed
    /// pointer backend is available in this session.
    WebKitSyntheticInput,
    /// Qt runs a shortcut in an inactive window only for the agent's own XI2
    /// master keyboard, which this host cannot add; a synthetic chord arrives
    /// and fires nothing (trycua/cua#7370).
    QtInactiveWindowShortcut,
}

impl BackgroundUnavailable {
    fn code(self) -> &'static str {
        "background_unavailable"
    }
    fn detail(self) -> &'static str {
        match self {
            Self::MenuOpenGrabsKeyboard => {
                "this menu only publishes its items once it is open, and an open menu takes the \
                 keyboard and pointer from the user until it closes, so their typing would be lost"
            }
            Self::ChromiumInput => {
                "Chromium/Electron drops synthetic pointer and keyboard events sent to \
                 a window that does not have the input focus. In the background only \
                 accessibility actions reach it: a left click on a button, link or \
                 other control, by element_token or at its pixel"
            }
            Self::SyntheticPointerDropped => {
                "this app reads pointer and wheel input only from real input devices and discards \
                 synthetic events, and this display server cannot add the agent's own pointer \
                 device, so the event would be lost"
            }
            Self::FocusedInputOnly => {
                "the requested target has no focus-free input backend; the remaining input route can only deliver to the globally focused widget"
            }
            Self::WebKitSyntheticInput => {
                "WebKitGTK rejects synthetic XSendEvent input and this session has no real target-addressed pointer backend"
            }
            Self::QtInactiveWindowShortcut => {
                "Qt runs a keyboard shortcut sent to a window that is not active only when it \
                 comes from the agent's own keyboard device, and this display server cannot add \
                 one (it needs a writable /dev/uinput, which Xvfb and Xtigervnc never offer); \
                 the synthetic chord would arrive and trigger nothing. For a command that is in \
                 a menu, invoke_menu runs it in the background"
            }
        }
    }
}

/// Build the structured `background_unavailable` error returned when a
/// `delivery_mode:"background"` injection has no Wayland backend. Mirrors the
/// Windows silent-drop error so callers branch on `code` identically.
pub fn background_unavailable_error(
    reason: BackgroundUnavailable,
) -> cua_driver_core::protocol::ToolResult {
    let detail = reason.detail();
    let mut fields = serde_json::json!({"detail":detail});
    if matches!(reason, BackgroundUnavailable::MenuOpenGrabsKeyboard) {
        fields["reason"] = "menu_open_grabs_keyboard".into();
    }
    cua_driver_core::delivery::background_unavailable_result(
        format!(
            "Background delivery is not available: {detail}. Retry this action with \
             delivery_mode:\"foreground\"; Cua Driver will activate the target window, \
             confirm it holds the input focus, and deliver real input to it."
        ),
        reason.code(),
        "background input is unavailable on this surface; retry this \
         action with delivery_mode:\"foreground\".",
        fields,
    )
}

/// An element whose AT-SPI extents do not fall inside its own toplevel: GTK4
/// reports empty extents for some widgets (a text view centre resolves to
/// (0,0), the GNOME hot corner), and a real pointer click there would hit
/// whatever is under that screen point. Refused before any input is sent.
#[derive(Debug)]
pub(crate) struct ElementBoundsUnusable {
    pub(crate) idx: usize,
    pub(crate) local: (f64, f64),
    pub(crate) window: (u32, u32),
}

impl std::fmt::Display for ElementBoundsUnusable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "element [{}] resolves to window-local ({:.0}, {:.0}), outside its {}x{} window; \
             the toolkit reported unusable AT-SPI extents, so no pointer input was sent",
            self.idx, self.local.0, self.local.1, self.window.0, self.window.1
        )
    }
}
impl std::error::Error for ElementBoundsUnusable {}

/// The focus-free real-pointer route existed but the press did not go
/// through, on a toolkit that would silently drop the synthetic fallback.
#[derive(Debug)]
pub(crate) struct BackgroundPointerFailed {
    pub(crate) reason: String,
}

impl std::fmt::Display for BackgroundPointerFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "background pointer delivery failed: the virtual master pointer route did not \
             go through ({}) and this toolkit drops synthetic pointer events, so no click \
             was delivered",
            self.reason
        )
    }
}
impl std::error::Error for BackgroundPointerFailed {}

/// Operator-facing hint attached to a background keyboard refusal on X11: the
/// focus-free route exists (XI2 MPX virtual master keyboard) but needs a
/// writable `/dev/uinput`, which is a one-time host setup step.
const UINPUT_KEYBOARD_HINT: &str = "Background keyboard delivery on X11 needs a virtual master \
    keyboard fed by a uinput device. Grant this process access to /dev/uinput \
    (modprobe uinput; chmod 0666 /dev/uinput, or add the driver's user to the \
    'input' group and restart it) and retry. Xvfb/Xtigervnc cannot hot-add \
    input devices, so the route is unavailable there.";

pub(crate) fn with_uinput_hint(mut refusal: ToolResult) -> ToolResult {
    refusal
        .content
        .push(cua_driver_core::protocol::Content::text(
            UINPUT_KEYBOARD_HINT,
        ));
    if let Some(structured) = refusal.structured_content.as_mut() {
        structured["hint"] = json!(UINPUT_KEYBOARD_HINT);
    }
    refusal
}

/// Honest refusal for a background keyboard action that has no focus-free
/// actuator. Carries the uinput hint whenever the MPX route is missing only
/// because `/dev/uinput` is not writable (the fixable case).
pub(crate) fn dispatch_unknown(
    summary: String,
    transport: cua_driver_core::action_record::ActionTransport,
    requested: cua_driver_core::action_record::RequestedDelivery,
    detail: Option<String>,
) -> ToolResult {
    use cua_driver_core::action_record::{ActionEffect, ActionExecutionRecord, ActualDelivery};
    let mut record =
        ActionExecutionRecord::builder(ActionEffect::Unverifiable, transport, requested)
            .actual_delivery(ActualDelivery::Unknown);
    if let Some(detail) = detail {
        record = record.detail(detail);
    }
    let record = record
        .build()
        .expect("uncertain semantic activation has no delivered count or replay");
    let public = serde_json::to_value(record.public_result().unwrap()).unwrap();
    ToolResult::error(summary)
        .with_structured(public)
        .with_action_record(record)
}

/// [`atspi_outcome_unknown`] for a `doAction` that failed after it was sent
/// ([`crate::atspi::InputMayHaveLanded`]).
/// Typed tool error for a Linux input failure: uinput permission, an occluded
/// target, or a real-pointer delivery that did not go through. Everything
/// else keeps its full error chain in the text.
pub(crate) fn linux_input_error(error: anyhow::Error) -> ToolResult {
    if crate::input::is_uinput_unavailable(&error) {
        return ToolResult::error(error.to_string()).with_structured(json!({
            "code": crate::input::UINPUT_UNAVAILABLE_CODE,
        }));
    }
    if let Some(occluded) = error.downcast_ref::<crate::input::TargetOccluded>() {
        let hint = format!(
            "The point is under window {}{}{}, which belongs to a different application, so \
             a background pointer press there would hit that window instead of the target; \
             no input was sent. Either act on that window (pass its window_id{} and click / \
             press keys there, or dismiss it), click the target by element_token (an AT-SPI \
             action that needs no pointer), or pick a point of the target that is not \
             covered (list_windows gives bounds and z_index).",
            occluded.covering_window,
            if occluded.covering_title.is_empty() {
                String::new()
            } else {
                format!(" \"{}\"", occluded.covering_title)
            },
            occluded
                .covering_pid
                .map(|pid| format!(" of pid {pid}"))
                .unwrap_or_default(),
            occluded
                .covering_pid
                .map(|pid| format!(" with pid {pid}"))
                .unwrap_or_default(),
        );
        return ToolResult::error(format!("{occluded}. {hint}")).with_structured(json!({
            "code": "target_occluded",
            "effect": "refused",
            "path": crate::input::MPX_POINTER_PATH,
            "target_window": occluded.target_window,
            "covering_window": occluded.covering_window,
            "covering_title": occluded.covering_title,
            "covering_pid": occluded.covering_pid,
            "screen_point": [occluded.x, occluded.y],
            "hint": hint,
        }));
    }
    if let Some(grab) = error.downcast_ref::<crate::input::PopupKeyboardGrab>() {
        let hint = format!(
            "Keys for pid {} cannot be delivered while its {} is open: the popup's keyboard \
             grab drops keys from the virtual keyboard, and the core keyboard would go to the \
             focused application instead. Dismiss the popup first (click outside it, or \
             click an item in it with pid/window_id={}), or click the popup's item by \
             element_token after get_window_state(pid={}, window_id={}); then retry.",
            grab.pid,
            grab.popup.describe(),
            grab.popup.window,
            grab.pid,
            grab.popup.window
        );
        return ToolResult::error(format!("{grab}. {hint}")).with_structured(json!({
            "code": "popup_keyboard_grab",
            "effect": "refused",
            "verified": false,
            "popup": grab.popup.to_json(),
            "focus_owner_pid": grab.focus_owner,
            "hint": hint,
        }));
    }
    if let Some(outside) = error.downcast_ref::<crate::input::PointOutsideWindow>() {
        let (bx, by, bw, bh) = outside.bounds;
        let hint = format!(
            "x/y are window-local pixels of window {} (0..{bw} x 0..{bh}, its top-left is at \
             screen ({bx}, {by})). Pass window-local coordinates from get_window_state's \
             screenshot, or screen pixels with coordinate_frame:\"desktop\".",
            outside.target_window
        );
        return ToolResult::error(format!("{outside}. {hint}")).with_structured(json!({
            "code": "point_outside_window",
            "effect": "refused",
            "path": crate::input::MPX_POINTER_PATH,
            "target_window": outside.target_window,
            "screen_point": [outside.screen_x, outside.screen_y],
            "window_point": [outside.window_x, outside.window_y],
            "window_bounds": { "x": bx, "y": by, "width": bw, "height": bh },
            "hint": hint,
        }));
    }
    if let Some(unusable) = error.downcast_ref::<ElementBoundsUnusable>() {
        let hint = "Re-snapshot with get_window_state and click by pixel (x/y) from the \
             screenshot, or pick a child element that reports a frame.";
        return ToolResult::error(format!("{unusable}. {hint}")).with_structured(json!({
            "code": "element_bounds_unavailable",
            "effect": "none",
            "element_index": unusable.idx,
            "hint": hint,
        }));
    }
    if let Some(failed) = error.downcast_ref::<BackgroundPointerFailed>() {
        let hint = "Click by element_token (AT-SPI action) or retry with \
             delivery_mode:\"foreground\".";
        return ToolResult::error(format!("{failed}. {hint}")).with_structured(json!({
            "code": "background_pointer_failed",
            "effect": "none",
            "path": crate::input::MPX_POINTER_PATH,
            "reason": failed.reason,
            "hint": hint,
        }));
    }
    ToolResult::error(format!("{error:#}"))
}

pub(crate) fn input_error_result(e: anyhow::Error) -> ToolResult {
    if let Some(sent) = e.downcast_ref::<crate::interaction::DeliveryUnknown>() {
        return dispatch_unknown(e.to_string(), sent.0, sent.2, Some(e.to_string()));
    }
    let text = e.to_string();
    if e.is::<crate::atspi::native::WriteDeclined>() {
        return ToolResult::error(text)
            .with_structured(json!({"code":"atspi_declined","effect":"refused"}));
    }
    if crate::input::is_uinput_unavailable(&e) {
        // The focus-free real-input route exists but this process cannot open
        // /dev/uinput: an honest refusal the operator can act on, not a bare
        // I/O error.
        let mut refusal = with_uinput_hint(crate::input::delivery::background_unavailable_error(
            crate::input::delivery::BackgroundUnavailable::FocusedInputOnly,
        ));
        if let Some(structured) = refusal.structured_content.as_mut() {
            structured["cause"] = json!(crate::input::UINPUT_UNAVAILABLE_CODE);
            structured["detail"] = json!(text);
        }
        return refusal;
    }
    match crate::input::foreground::error_code(&e) {
        Some(code) if text.ends_with(crate::wayland::NOTHING_TYPED) => {
            ToolResult::error(text.clone()).with_structured(json!({
                "code": code,
                "detail": text,
                "effect": "none",
                // Set here so it isn't the generic hint for this code, which
                // blames a window that could not be brought forward.
                "hint": "This text can't be typed right now, so nothing was sent. The detail says why.",
                "suggestion": "Use set_value on the element, or clipboard_write and then hotkey ctrl+v.",
            }))
        }
        Some(code) => ToolResult::error(text.clone()).with_structured(json!({
            "code": code,
            "detail": text,
            "effect": "none",
            "suggestion": if code == crate::input::foreground::CODE_TIMEOUT {
                "Take a screenshot (get_desktop_state) to confirm the desktop is responsive, then retry once."
            } else {
                crate::wayland::niri::refusal_suggestion(&text).unwrap_or(
                    "Call bring_to_front on the window (or its modal dialog), confirm with get_window_state, then retry.",
                )
            },
        })),
        None => linux_input_error(e),
    }
}

#[cfg(test)]
#[test]
fn a_refused_text_says_why_instead_of_blaming_a_window() {
    let mut refused =
        input_error_result(crate::wayland::type_text_focused("abc\u{8}").unwrap_err());
    cua_driver_core::recovery_hint::annotate(
        "type_text",
        &cua_driver_core::recovery_hint::Seed::from_args(&json!({})),
        &mut refused,
    );
    assert_eq!(
        refused.structured_content.unwrap(),
        json!({
            "code": "foreground_unavailable",
            "detail": "foreground_unavailable: control character U+0008 cannot be typed; nothing was typed",
            "effect": "none",
            "hint": "This text can't be typed right now, so nothing was sent. The detail says why.",
            "suggestion": "Use set_value on the element, or clipboard_write and then hotkey ctrl+v.",
        })
    );
}

#[cfg(test)]
#[test]
fn a_niri_refusal_suggests_its_own_remedy_instead_of_bring_to_front() {
    let refused = input_error_result(anyhow::anyhow!(
        "foreground_unavailable: the niri layout changed after the get_desktop_state screenshot, so its pixels may be elsewhere now; take a new screenshot"
    ));
    let structured = refused.structured_content.unwrap();
    assert_eq!(structured["code"], "foreground_unavailable");
    assert!(structured["suggestion"]
        .as_str()
        .unwrap()
        .starts_with("Take a new screenshot"));
}

pub(crate) fn isolated_hyprland_refusal(detail: impl Into<String>) -> ToolResult {
    let detail = detail.into();
    ToolResult::error(format!("background_unavailable: {detail}")).with_structured(json!({
        "ok": false, "code": "background_unavailable", "reason": "unsupported_operation",
        "detail": detail, "route": "synthetic_events", "verified": false, "effect": "refused"
    }))
}

#[cfg(test)]
fn isolated_hyprland_result(result: anyhow::Result<Value>) -> ToolResult {
    hyprland_input_result(result, false)
}

pub(crate) fn hyprland_input_result(result: anyhow::Result<Value>, foreground: bool) -> ToolResult {
    use cua_driver_core::action_record::{
        ActionEffect, ActionExecutionRecord, ActionTransport, ActualDelivery, RequestedDelivery,
    };
    let record = |effect| {
        ActionExecutionRecord::builder(
            effect,
            if foreground {
                ActionTransport::LinuxHyprlandForegroundInput
            } else {
                ActionTransport::LinuxHyprlandIsolatedInput
            },
            if foreground {
                RequestedDelivery::Foreground
            } else {
                RequestedDelivery::Background
            },
        )
    };
    let actual = if foreground {
        ActualDelivery::Foreground
    } else {
        ActualDelivery::Background
    };
    let unavailable = if foreground {
        "foreground_unavailable"
    } else {
        "background_unavailable"
    };
    match result {
        Ok(value) if value["ok"] == true => {
            let outcome = record(ActionEffect::Unverifiable).actual_delivery(actual);
            if value["admission"] == "user" {
                let detail = "Admitted by the user's hyprland-apps.txt, not qualified by Cua.";
                ToolResult::text(format!(
                    "Dispatched exact-target Hyprland input; application effect is unverifiable. \
                     {detail}"
                ))
                .with_structured(json!({"ok": true, "admission": "user"}))
                .with_action_record(
                    outcome
                        .detail(detail)
                        .build()
                        .expect("isolated input record is valid"),
                )
            } else {
                ToolResult::text(
                    "Dispatched exact-target Hyprland input; application effect is unverifiable.",
                )
                .with_action_record(outcome.build().expect("isolated input record is valid"))
            }
        }
        Ok(mut value) => {
            if foreground && value["code"] == "foreground_partial_unknown" {
                return hyprland_input_result(
                    Err(crate::wayland::hyprland_input::unknown_dispatch(
                        anyhow::anyhow!(
                            "{}",
                            value["detail"]
                                .as_str()
                                .unwrap_or("foreground acquisition may have changed focus")
                        ),
                        value["delivery"]["delivered_count"]
                            .as_u64()
                            .and_then(|count| u32::try_from(count).ok())
                            .unwrap_or(0),
                    )),
                    true,
                );
            }
            let code = value["code"]
                .as_str()
                .unwrap_or("protocol_error")
                .to_owned();
            let detail = value["detail"]
                .as_str()
                .unwrap_or("input refused")
                .to_owned();
            let refusal = if code == "stale_geometry" {
                "stale_observation"
            } else {
                unavailable
            };
            if !foreground && code.starts_with("client_") {
                value["hint"] = json!(
                    "This app does not take background pointer or key input on Hyprland's \
                     agent seats. Use element_token (accessibility actions), the browser \
                     tools for a browser page, or delivery_mode:\"foreground\"."
                );
            }
            value["reason"] = json!(code);
            value["code"] = json!(refusal);
            value["route"] = json!(if foreground {
                "global_input"
            } else {
                "synthetic_events"
            });
            value["verified"] = json!(false);
            let delivered = value["delivery"]["delivered_count"]
                .as_u64()
                .and_then(|count| u32::try_from(count).ok())
                .filter(|count| *count > 0);
            // Keys or wheel packets the compositor acknowledged before the
            // stop stay reported, so a caller does not read them as unsent.
            let partial = delivered.filter(|_| value["effect"] == "partial");
            let outcome = if let Some(count) = partial {
                record(ActionEffect::Partial)
                    .actual_delivery(actual)
                    .delivered_count(count)
            } else {
                value["effect"] = json!("refused");
                value
                    .as_object_mut()
                    .expect("protocol reply is an object")
                    .remove("delivery");
                record(ActionEffect::Refused)
            }
            .detail(&detail)
            .build()
            .expect("isolated input outcome is valid");
            ToolResult::error(format!("{refusal} ({code}): {detail}"))
                .with_structured(value)
                .with_action_record(outcome)
        }
        Err(error) if error.is::<crate::wayland::hyprland_input::LaneBusy>() => {
            hyprland_input_result(
                Ok(json!({
                    "ok": false, "code": "lane_busy", "detail": error.to_string()
                })),
                foreground,
            )
        }
        Err(error) if error.is::<crate::wayland::hyprland_input::ActionCancelled>() => {
            hyprland_input_result(
                Ok(json!({
                    "ok": false, "code": "cancelled", "detail": error.to_string()
                })),
                foreground,
            )
        }
        Err(error) => {
            let count = error
                .downcast_ref::<crate::wayland::hyprland_input::DispatchUnknown>()
                .map(|error| error.acknowledged_phases)
                .filter(|count| *count > 0);
            let effect = if count.is_some() {
                ActionEffect::Partial
            } else {
                ActionEffect::Unverifiable
            };
            let mut outcome = record(effect)
                .actual_delivery(ActualDelivery::Unknown)
                .detail(error.to_string());
            if let Some(count) = count {
                outcome = outcome.delivered_count(count);
            }
            let outcome = outcome
                .build()
                .expect("unknown delivery preserves acknowledged progress");
            let mut value = serde_json::to_value(outcome.public_result().unwrap()).unwrap();
            value["ok"] = json!(false);
            value["code"] = json!(unavailable);
            value["reason"] = json!("transport_or_protocol_error");
            value["detail"] = json!(error.to_string());
            ToolResult::error(format!("{unavailable}: {error}"))
                .with_structured(value)
                .with_action_record(outcome)
        }
    }
}

pub(crate) fn plugin_refusal(
    plan: crate::interaction::Admitted,
    detail: impl Into<String>,
) -> ToolResult {
    if plan.plugin_foreground() {
        foreground_hyprland_refusal(detail)
    } else {
        isolated_hyprland_refusal(detail)
    }
}

pub(crate) fn foreground_hyprland_refusal(detail: impl Into<String>) -> ToolResult {
    hyprland_input_result(
        Ok(json!({
            "ok": false, "code": "unsupported_operation", "detail": detail.into()
        })),
        true,
    )
}

#[cfg(test)]
#[test]
fn a_user_admitted_dispatch_says_the_user_qualified_it() {
    let user = isolated_hyprland_result(Ok(json!({"ok": true, "admission": "user"})));
    assert_eq!(user.is_error, None);
    assert_eq!(
        user.structured_content.as_ref().unwrap()["admission"],
        "user"
    );
    assert!(serde_json::to_string(&user.content)
        .unwrap()
        .contains("not qualified by Cua"));
    assert!(user
        .action_record
        .unwrap()
        .detail
        .unwrap()
        .contains("hyprland-apps.txt"));
    let driver = isolated_hyprland_result(Ok(json!({"ok": true})));
    assert!(driver.structured_content.is_none());
    assert!(driver.action_record.unwrap().detail.is_none());
}

#[cfg(test)]
#[test]
fn background_client_refusals_name_the_alternatives() {
    for code in ["client_not_bound", "client_xwayland", "client_unattested"] {
        let result = isolated_hyprland_result(Ok(json!({"ok":false,"code":code,"detail":code})));
        let value = result.structured_content.as_ref().unwrap();
        assert_eq!(value["code"], "background_unavailable");
        assert_eq!(value["reason"], code);
        assert!(value["hint"].as_str().unwrap().contains("element_token"));
    }
    let foreground = hyprland_input_result(
        Ok(json!({"ok":false,"code":"client_not_bound","detail":"client_not_bound"})),
        true,
    );
    assert!(foreground.structured_content.as_ref().unwrap()["hint"].is_null());
    let other = isolated_hyprland_result(Ok(
        json!({"ok":false,"code":"primary_target_busy","detail":"primary_target_busy"}),
    ));
    assert!(other.structured_content.as_ref().unwrap()["hint"].is_null());
}

#[cfg(test)]
#[test]
fn isolated_hyprland_refused_partial_and_unknown_outcomes_stay_distinct() {
    let busy = isolated_hyprland_result(Err(crate::wayland::hyprland_input::LaneBusy.into()));
    let content = busy.structured_content.as_ref().unwrap();
    assert_eq!(content["reason"], "lane_busy");
    assert_eq!(content["effect"], "refused");
    assert!(content.get("delivery").is_none());
    assert!(busy
        .action_record
        .unwrap()
        .public_result()
        .unwrap()
        .delivery
        .is_none());

    let refused = isolated_hyprland_result(Ok(
        json!({"ok":false,"code":"stale_target","detail":"stale_target"}),
    ));
    assert_eq!(
        refused.structured_content.as_ref().unwrap()["effect"],
        "refused"
    );
    let public = refused.action_record.unwrap().public_result().unwrap();
    assert!(public.delivery.is_none());
    public.validate_invariants().unwrap();

    for foreground in [false, true] {
        let stale = hyprland_input_result(
            Ok(json!({"ok":false,"code":"stale_geometry","detail":"stale_geometry"})),
            foreground,
        );
        let value = stale.structured_content.as_ref().unwrap();
        assert_eq!(value["code"], "stale_observation");
        assert_eq!(value["reason"], "stale_geometry");
        assert_eq!(value["effect"], "refused");
        assert!(stale
            .action_record
            .unwrap()
            .public_result()
            .unwrap()
            .delivery
            .is_none());
    }

    let partial = isolated_hyprland_result(Ok(
        json!({"ok":false,"code":"cancelled","detail":"cancelled",
        "effect":"partial","delivery":{"mode":"background","delivered_count":1}}),
    ));
    let public = partial.action_record.unwrap().public_result().unwrap();
    assert_eq!(public.effect, cua_driver_contract::ActionEffect::Partial);
    assert_eq!(public.delivery.unwrap().delivered_count, Some(1));

    // Text interrupted after three keys: those keys landed, so the result is
    // partial with its count, never a refusal that reads as "nothing sent".
    let typed = isolated_hyprland_result(Ok(json!({
        "ok": false, "code": "text_interrupted", "detail": "lane lost",
        "effect": "partial", "delivery": {"mode": "background", "delivered_count": 3}
    })));
    let content = typed.structured_content.as_ref().unwrap();
    assert_eq!(content["effect"], "partial");
    assert_eq!(content["delivery"]["delivered_count"], 3);
    assert!(content.get("escalation").is_none());
    let public = typed.action_record.unwrap().public_result().unwrap();
    public.validate_invariants().unwrap();
    assert_eq!(public.effect, cua_driver_contract::ActionEffect::Partial);
    let delivery = public.delivery.unwrap();
    assert_eq!(
        delivery.mode,
        cua_driver_contract::ActionDeliveryMode::Background
    );
    assert_eq!(delivery.delivered_count, Some(3));

    let unknown = isolated_hyprland_result(Err(anyhow::anyhow!("connection lost")));
    let public = unknown.action_record.unwrap().public_result().unwrap();
    assert_eq!(
        public.effect,
        cua_driver_contract::ActionEffect::Unverifiable
    );
    assert_eq!(
        public.delivery.as_ref().unwrap().mode,
        cua_driver_contract::ActionDeliveryMode::Unknown
    );
    assert_eq!(public.delivery.unwrap().delivered_count, None);

    let unknown_after_start = isolated_hyprland_result(Err(
        crate::wayland::hyprland_input::unknown_dispatch(anyhow::anyhow!("connection lost"), 1),
    ));
    let public = unknown_after_start
        .action_record
        .unwrap()
        .public_result()
        .unwrap();
    public.validate_invariants().unwrap();
    assert_eq!(public.effect, cua_driver_contract::ActionEffect::Partial);
    let delivery = public.delivery.unwrap();
    assert_eq!(
        delivery.mode,
        cua_driver_contract::ActionDeliveryMode::Unknown
    );
    assert_eq!(delivery.delivered_count, Some(1));
}

#[cfg(test)]
#[test]
fn experimental_pending_grant_is_an_error_with_operator_context() {
    let result = isolated_hyprland_result(Ok(json!({
        "ok": false, "code": "permission_required", "detail": "external approval pending",
        "epoch": "epoch", "challenge": "challenge", "target": "target", "revision": 3
    })));
    assert_eq!(result.is_error, Some(true));
    let value = result.structured_content.unwrap();
    assert_eq!(value["code"], "background_unavailable");
    assert_eq!(value["reason"], "permission_required");
    assert_eq!(value["challenge"], "challenge");
    assert_eq!(value["target"], "target");
    assert_eq!(value["revision"], 3);
    assert_eq!(value["verified"], false);
}

#[cfg(test)]
#[test]
fn experimental_dispatch_does_not_claim_application_success() {
    let result = isolated_hyprland_result(Ok(json!({
        "ok": true, "effect": "unverifiable", "route": "synthetic_events"
    })));
    assert_ne!(result.is_error, Some(true));
    let public = result.action_record.unwrap().public_result().unwrap();
    public.validate_invariants().unwrap();
    let value = serde_json::to_value(public).unwrap();
    assert_eq!(value["effect"], "unverifiable");
    assert_eq!(value["route"], "synthetic_events");
    assert!(value.get("verified").is_none());
}

#[cfg(test)]
#[test]
fn foreground_hyprland_reports_foreground_and_preserves_partial_progress() {
    use cua_driver_core::action_record::{ActionTransport, RequestedDelivery};
    for (reply, expected_effect, count) in [
        (json!({"ok":true}), "unverifiable", None),
        (
            json!({"ok":false,"code":"stale_target","detail":"stale"}),
            "refused",
            None,
        ),
        (
            json!({"ok":false,"code":"cancelled","detail":"cancelled","effect":"partial",
            "delivery":{"mode":"foreground","delivered_count":3}}),
            "partial",
            Some(3),
        ),
    ] {
        let result = hyprland_input_result(Ok(reply), true);
        let record = result.action_record.unwrap();
        assert_eq!(
            record.transport,
            ActionTransport::LinuxHyprlandForegroundInput
        );
        assert_eq!(record.requested_delivery, RequestedDelivery::Foreground);
        let public = record.public_result().unwrap();
        public.validate_invariants().unwrap();
        let value = serde_json::to_value(public).unwrap();
        assert_eq!(value["route"], "global_input");
        assert_eq!(value["effect"], expected_effect);
        if expected_effect == "refused" {
            assert!(value.get("delivery").is_none());
        } else {
            assert_eq!(value["delivery"]["mode"], "foreground");
            assert_eq!(value["delivery"]["delivered_count"].as_u64(), count);
        }
    }
    for reply in [
        Err(crate::wayland::hyprland_input::unknown_dispatch(
            anyhow::anyhow!("lost"),
            2,
        )),
        Ok(json!({"ok":false,"code":"foreground_partial_unknown","detail":"focus changed"})),
    ] {
        let unknown = hyprland_input_result(reply, true);
        let value =
            serde_json::to_value(unknown.action_record.unwrap().public_result().unwrap()).unwrap();
        assert_eq!(value["delivery"]["mode"], "unknown");
        assert_ne!(value["effect"], "refused");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focused_input_refusal_does_not_claim_an_x11_backend() {
        let result = background_unavailable_error(BackgroundUnavailable::FocusedInputOnly);
        let structured = result.structured_content.as_ref().unwrap();
        assert_eq!(structured["code"], "background_unavailable");
        assert_eq!(result.is_error, Some(true));
        assert_eq!(structured["escalation"]["recommended"], "foreground");
        assert_eq!(
            structured["suggestion"],
            cua_driver_core::delivery::FOREGROUND_RETRY_SUGGESTION
        );
        let detail = structured["detail"].as_str().unwrap();
        assert!(detail.contains("globally focused widget"));
        assert!(!detail.contains("XTest"));
        assert!(!detail.contains("X11"));
        let text = result
            .content
            .iter()
            .filter_map(|content| match content {
                cua_driver_core::protocol::Content::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!text.contains("XTest"));
        assert!(!text.contains("X11"));
        assert!(text.contains("delivery_mode:\"foreground\""));
    }

    #[test]
    fn delivery_mode_schema_advertises_two_modes() {
        let s = delivery_mode_schema();
        let en: Vec<&str> = s["enum"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert_eq!(en, vec!["background", "foreground"]);
        assert_eq!(s["default"], "background");
        let description = s["description"]
            .as_str()
            .expect("delivery_mode description");
        assert!(!description.contains("bring_to_front"));
    }
}
