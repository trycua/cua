// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Interactive input through the cua-driver tools.
//!
//! Windows and Hyprland interactive batches are folded into whole gestures
//! with the shared [`GestureFolder`] and passed to the existing cua-driver
//! tools (`click`, `drag`, `scroll`, `press_key`, `type_text`). Hyprland tools
//! use virtual pointer/keyboard input and plugin seats for background windows;
//! Windows tools use their qualified native delivery routes. This adapter
//! does not inject input itself.
//!
//! Addressing follows the one-shot action path: a window gets `pid`,
//! `window_id` and window-local capture pixels with the session's delivery
//! mode; a display gets `scope: desktop` and desktop pixels for the pointer,
//! and its keys and text go to the focused window in the foreground (the
//! gRPC backend's Linux keyboard rule; the desktop scope when nothing is
//! focused, and for a Super chord so the compositor's bindings see it). A
//! display has no window to address background input to, so a background
//! session on one is refused with `WouldRequireActivation`, as on X11 and
//! macOS. A window gesture also preserves an activation-required
//! refusal from the driver when its background route cannot reach the target.
//!
//! Windows desktop leases also forward hover (a move while no button is held)
//! through `click(button="none")`. Other hover produces no tool call. A key's down edge
//! is a whole press; clicks and drags are folded until release rather than
//! delivered as held edges.

// Used by Windows and Linux (Hyprland); compiled everywhere so its
// behavior is tested on every host.
#![cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]

use std::sync::{Arc, Mutex};
use std::time::Instant;

use cua_driver_core::interactive_input::gestures::{Gesture, GestureFolder};
use cua_driver_core::interactive_input::{
    validate_batch, InteractiveDeliveryMode, InteractiveInputEvent, Modifier, PointerButton,
    PointerPhase,
};
use cua_media_protocol::InteractiveInputBatch;
use cua_spacesd_provider_api::{
    InteractiveInputLease, InteractiveInputOutcome, ProviderDisplay, ProviderError,
    ProviderErrorCode, ProviderTargetId,
};
use serde_json::{json, Map, Value};

use crate::driver_input::{driver_batch, interactive_error};

/// Invokes one cua-driver tool and waits for its result.
pub(crate) trait GestureTools: Send + Sync + 'static {
    fn invoke(&self, tool: &str, arguments: Map<String, Value>) -> Result<(), ProviderError>;
}

/// Target pixel extent, read at every batch (a window can be resized).
pub(crate) type Extent = Box<dyn Fn() -> Option<(u32, u32)> + Send + Sync>;

/// The focused window's native `(pid, window_id)`, read at every key.
pub(crate) type Focused = Box<dyn Fn() -> Option<(i64, u64)> + Send + Sync>;

/// What a lease addresses.
pub(crate) enum ToolInputTarget {
    /// A catalogued window. Tool coordinates are window-local capture pixels.
    Window {
        pid: i64,
        window_id: u64,
        extent: Extent,
    },
    /// A whole display. Tool coordinates are desktop pixels.
    Display {
        origin_px: (f64, f64),
        extent: (u32, u32),
        focused: Focused,
    },
}

impl ToolInputTarget {
    /// The desktop-pixel frame of a display.
    pub(crate) fn display(display: &ProviderDisplay, focused: Focused) -> Self {
        let scale = if display.scale_factor > 0.0 {
            display.scale_factor
        } else {
            1.0
        };
        Self::Display {
            origin_px: (display.bounds.0 * scale, display.bounds.1 * scale),
            extent: (display.native_width_px, display.native_height_px),
            focused,
        }
    }
}

/// Open a tool-backed input lease on `target`. A display target (see
/// [`crate::display_key`]) is looked up with `display`, never in the window
/// catalog, and its keys go to the window `focused` names; any other target
/// is resolved with `window`.
pub(crate) fn open(
    target: &ProviderTargetId,
    mode: InteractiveDeliveryMode,
    window: impl FnOnce(&ProviderTargetId) -> Result<ToolInputTarget, ProviderError>,
    display: impl FnOnce(&str) -> Result<ProviderDisplay, ProviderError>,
    focused: Focused,
    tools: Arc<dyn GestureTools>,
) -> Result<ToolInputLease, ProviderError> {
    let target = match crate::display_key(target) {
        Some(display_id) => {
            if mode == InteractiveDeliveryMode::Background {
                return Err(ProviderError::new(
                    ProviderErrorCode::WouldRequireActivation,
                    "a display has no window to address background input to",
                ));
            }
            ToolInputTarget::display(&display(&display_id)?, focused)
        }
        None => window(target)?,
    };
    Ok(ToolInputLease {
        target,
        mode,
        tools,
        fold: Mutex::new(Fold::default()),
        desktop_hover: false,
    })
}

pub(crate) struct ToolInputLease {
    target: ToolInputTarget,
    mode: InteractiveDeliveryMode,
    tools: Arc<dyn GestureTools>,
    fold: Mutex<Fold>,
    desktop_hover: bool,
}

/// The gesture fold, and the button a viewer holds for desktop hover.
#[derive(Default)]
struct Fold {
    folder: GestureFolder,
    held: Option<PointerButton>,
}

impl Fold {
    /// The point of a hover move. Viewers send drag samples as button-less
    /// moves too, so a move is hover only while no button is held; the held
    /// button is tracked as [`GestureFolder`] tracks its press.
    fn hover(&mut self, event: &InteractiveInputEvent) -> Option<(f64, f64)> {
        let InteractiveInputEvent::Pointer {
            phase,
            button,
            x_normalized,
            y_normalized,
            ..
        } = event
        else {
            return None;
        };
        let pressed = button.unwrap_or(PointerButton::Left);
        match phase {
            PointerPhase::Move if button.is_none() && self.held.is_none() => {
                return Some((*x_normalized, *y_normalized));
            }
            PointerPhase::Move => {}
            PointerPhase::Down => self.held = Some(pressed),
            PointerPhase::Up if self.held == Some(pressed) => self.held = None,
            PointerPhase::Up => {}
            PointerPhase::Cancel => self.held = None,
        }
        None
    }
}

fn button_name(button: PointerButton) -> &'static str {
    match button {
        PointerButton::Left => "left",
        PointerButton::Right => "right",
        PointerButton::Middle => "middle",
    }
}

/// Driver modifier names (the X11 session's mapping: Command is Super).
fn modifier_names(modifiers: &[Modifier]) -> Vec<&'static str> {
    modifiers
        .iter()
        .filter_map(|modifier| match modifier {
            Modifier::Shift => Some("shift"),
            Modifier::Control => Some("ctrl"),
            Modifier::Option => Some("alt"),
            Modifier::Command => Some("super"),
            Modifier::Function => None,
        })
        .collect()
}

/// Driver key names for the viewers' key vocabulary.
fn key_name(key: &str) -> String {
    match key.to_ascii_lowercase().as_str() {
        "arrowup" => "up".into(),
        "arrowdown" => "down".into(),
        "arrowleft" => "left".into(),
        "arrowright" => "right".into(),
        "command" | "cmd" => "super".into(),
        "option" => "alt".into(),
        _ => key.to_owned(),
    }
}

fn window_arguments(pid: i64, window_id: u64, mode: InteractiveDeliveryMode) -> Map<String, Value> {
    let mut arguments = Map::new();
    arguments.insert("pid".into(), pid.into());
    arguments.insert("window_id".into(), window_id.into());
    arguments.insert(
        "delivery_mode".into(),
        match mode {
            InteractiveDeliveryMode::Background => "background",
            InteractiveDeliveryMode::PersistentForeground => "foreground",
        }
        .into(),
    );
    // The stream already observes the target; skip the agent path's
    // post-action window-change poll.
    arguments.insert("_skip_window_change_detection".into(), true.into());
    arguments
}

fn desktop_arguments() -> Map<String, Value> {
    let mut arguments = Map::new();
    arguments.insert("scope".into(), "desktop".into());
    arguments
}

/// Desktop pointer input from a person driving the display. The macOS driver
/// refuses a desktop pointer action over a background app unless the caller
/// accepts using the real pointer; this viewer is the person at the pointer.
fn desktop_pointer_arguments() -> Map<String, Value> {
    #[allow(unused_mut)]
    let mut arguments = desktop_arguments();
    #[cfg(target_os = "macos")]
    arguments.insert("delivery_mode".into(), "foreground".into());
    arguments
}

impl ToolInputLease {
    /// The Windows driver can move the real desktop pointer. Window scope
    /// moves only its agent overlay, so never opt that route into hover.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub(crate) fn with_desktop_hover(mut self) -> Self {
        self.desktop_hover = matches!(self.target, ToolInputTarget::Display { .. })
            && self.mode == InteractiveDeliveryMode::PersistentForeground;
        self
    }

    fn extent(&self) -> Result<(u32, u32), ProviderError> {
        let extent = match &self.target {
            ToolInputTarget::Window { extent, .. } => extent(),
            ToolInputTarget::Display { extent, .. } => Some(*extent),
        };
        extent
            .filter(|(width, height)| *width > 0 && *height > 0)
            .ok_or_else(|| {
                ProviderError::new(
                    ProviderErrorCode::TargetUnavailable,
                    "the target's pixel geometry is unavailable",
                )
            })
    }

    /// Base arguments addressing the target's pointer, without a point.
    fn base(&self) -> Map<String, Value> {
        match &self.target {
            ToolInputTarget::Window { pid, window_id, .. } => {
                window_arguments(*pid, *window_id, self.mode)
            }
            ToolInputTarget::Display { .. } => desktop_pointer_arguments(),
        }
    }

    /// Base arguments for a key or text: a display's keys go to the focused
    /// window in the foreground, as a physical keyboard's would. A Super
    /// chord goes to the desktop scope instead: the window-addressed key
    /// reaches the client's keyboard past the compositor's key bindings
    /// (Hyprland binds Super), and the desktop scope's virtual keyboard
    /// passes through them as a physical key does.
    fn keyboard_base(&self, modifiers: &[Modifier]) -> Map<String, Value> {
        match &self.target {
            ToolInputTarget::Display { .. } if modifiers.contains(&Modifier::Command) => {
                desktop_arguments()
            }
            ToolInputTarget::Display { focused, .. } => match focused() {
                Some((pid, window_id)) => window_arguments(
                    pid,
                    window_id,
                    InteractiveDeliveryMode::PersistentForeground,
                ),
                None => desktop_arguments(),
            },
            ToolInputTarget::Window { .. } => self.base(),
        }
    }

    /// A normalized point in the tool's coordinate frame.
    fn point(&self, x: f64, y: f64, extent: (u32, u32)) -> (f64, f64) {
        let local = (
            (x * f64::from(extent.0.saturating_sub(1))).round(),
            (y * f64::from(extent.1.saturating_sub(1))).round(),
        );
        match &self.target {
            ToolInputTarget::Window { .. } => local,
            ToolInputTarget::Display { origin_px, .. } => {
                (origin_px.0 + local.0, origin_px.1 + local.1)
            }
        }
    }

    /// The tool call for one gesture.
    fn call(
        &self,
        gesture: Gesture,
        extent: (u32, u32),
    ) -> Vec<(&'static str, Map<String, Value>)> {
        let pointer = || self.base();
        match gesture {
            Gesture::Click {
                x,
                y,
                button,
                count,
                modifiers,
            } => {
                let mut arguments = pointer();
                let (x, y) = self.point(x, y, extent);
                arguments.insert("x".into(), x.into());
                arguments.insert("y".into(), y.into());
                arguments.insert("button".into(), button_name(button).into());
                if count > 1 {
                    arguments.insert("count".into(), count.into());
                }
                let modifiers = modifier_names(&modifiers);
                if !modifiers.is_empty() {
                    arguments.insert("modifier".into(), json!(modifiers));
                }
                vec![("click", arguments)]
            }
            Gesture::Drag {
                from,
                to,
                button,
                modifiers,
            } => {
                let mut arguments = pointer();
                let from = self.point(from.0, from.1, extent);
                let to = self.point(to.0, to.1, extent);
                arguments.insert("from_x".into(), from.0.into());
                arguments.insert("from_y".into(), from.1.into());
                arguments.insert("to_x".into(), to.0.into());
                arguments.insert("to_y".into(), to.1.into());
                arguments.insert("button".into(), button_name(button).into());
                let modifiers = modifier_names(&modifiers);
                if !modifiers.is_empty() {
                    arguments.insert("modifier".into(), json!(modifiers));
                }
                vec![("drag", arguments)]
            }
            Gesture::Scroll { x, y, dx, dy } => {
                let mut arguments = pointer();
                let (x, y) = self.point(x, y, extent);
                arguments.insert("x".into(), x.into());
                arguments.insert("y".into(), y.into());
                let mut calls = Vec::new();
                for (amount, negative, positive) in [(dy, "up", "down"), (dx, "left", "right")] {
                    if amount == 0 {
                        continue;
                    }
                    let mut arguments = arguments.clone();
                    arguments.insert(
                        "direction".into(),
                        if amount < 0 { negative } else { positive }.into(),
                    );
                    // The tool takes at most 50 steps per call.
                    arguments.insert("amount".into(), amount.unsigned_abs().min(50).into());
                    calls.push(("scroll", arguments));
                }
                calls
            }
            Gesture::Key { key, modifiers } => {
                let mut arguments = self.keyboard_base(&modifiers);
                arguments.insert("key".into(), key_name(&key).into());
                let modifiers = modifier_names(&modifiers);
                if !modifiers.is_empty() {
                    arguments.insert("modifiers".into(), json!(modifiers));
                }
                vec![("press_key", arguments)]
            }
            Gesture::Text { text } => {
                let mut arguments = self.keyboard_base(&[]);
                arguments.insert("text".into(), text.into());
                vec![("type_text", arguments)]
            }
        }
    }
}

impl InteractiveInputLease for ToolInputLease {
    fn dispatch(
        &self,
        batch: &InteractiveInputBatch,
    ) -> Result<InteractiveInputOutcome, ProviderError> {
        let started = Instant::now();
        let batch = driver_batch(batch)?;
        let through = validate_batch(&batch).map_err(interactive_error)?;
        let extent = self.extent()?;
        let mut fold = self
            .fold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut calls = Vec::new();
        // The events between hover moves fold together, so consecutive
        // scrolls and text stay one tool call each.
        let mut run = 0;
        if self.desktop_hover {
            for (index, event) in batch.events.iter().enumerate() {
                let Some((x, y)) = fold.hover(event) else {
                    continue;
                };
                for gesture in fold.folder.fold(&batch.events[run..index], extent, started) {
                    calls.extend(self.call(gesture, extent));
                }
                let (x, y) = self.point(x, y, extent);
                let mut arguments = desktop_pointer_arguments();
                arguments.insert("x".into(), x.into());
                arguments.insert("y".into(), y.into());
                arguments.insert("button".into(), "none".into());
                calls.push(("click", arguments));
                run = index + 1;
            }
        }
        for gesture in fold.folder.fold(&batch.events[run..], extent, started) {
            calls.extend(self.call(gesture, extent));
        }
        drop(fold);
        for (tool, arguments) in calls {
            self.tools.invoke(tool, arguments)?;
        }
        Ok(InteractiveInputOutcome {
            through_sequence: through,
            event_count: batch.events.len(),
            dispatch_micros: started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64,
        })
    }

    /// Gestures are delivered whole, so nothing is held down; forget a
    /// half-finished press.
    fn release_all(&self) {
        *self
            .fold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Fold::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_media_protocol::{
        InputGesturePhase, InputKeyState, InputPointerButton, InputPointerPhase,
        InteractiveInputEvent, TargetEpoch, WindowSessionId,
    };
    use cua_spacesd_provider_api::BackendTargetKey;

    #[derive(Default)]
    struct Recorded(Mutex<Vec<(String, Value)>>);

    impl GestureTools for Recorded {
        fn invoke(&self, tool: &str, arguments: Map<String, Value>) -> Result<(), ProviderError> {
            self.0
                .lock()
                .unwrap()
                .push((tool.to_owned(), Value::Object(arguments)));
            Ok(())
        }
    }

    fn display() -> ProviderDisplay {
        ProviderDisplay {
            id: "Virtual-1".into(),
            name: "Virtual-1".into(),
            primary: true,
            bounds: (0.0, 0.0, 1280.0, 800.0),
            native_width_px: 1280,
            native_height_px: 800,
            scale_factor: 1.0,
            refresh_rate_hz: 60,
        }
    }

    fn display_target() -> ProviderTargetId {
        ProviderTargetId {
            key: BackendTargetKey::new("display:Virtual-1"),
            epoch: TargetEpoch(1),
        }
    }

    fn window_target() -> ProviderTargetId {
        ProviderTargetId {
            key: BackendTargetKey::new("macos:4242:77"),
            epoch: TargetEpoch(1),
        }
    }

    fn batch(first_sequence: u64, events: Vec<InteractiveInputEvent>) -> InteractiveInputBatch {
        InteractiveInputBatch {
            session_id: WindowSessionId("media-1".into()),
            first_sequence,
            events,
        }
    }

    fn pointer(phase: InputPointerPhase, x: f64, y: f64) -> InteractiveInputEvent {
        InteractiveInputEvent::Pointer {
            phase,
            button: Some(InputPointerButton::Left),
            x_normalized: x,
            y_normalized: y,
            modifiers: Vec::new(),
        }
    }

    /// A button-less move: hover, or a drag sample while a button is held.
    fn moved(x: f64, y: f64) -> InteractiveInputEvent {
        InteractiveInputEvent::Pointer {
            phase: InputPointerPhase::Move,
            button: None,
            x_normalized: x,
            y_normalized: y,
            modifiers: Vec::new(),
        }
    }

    fn wheel(x: f64, y: f64, delta_y: f64) -> InteractiveInputEvent {
        InteractiveInputEvent::Scroll {
            x_normalized: x,
            y_normalized: y,
            delta_x: 0.0,
            delta_y,
            phase: InputGesturePhase::None,
            momentum_phase: InputGesturePhase::None,
            precise: false,
        }
    }

    fn key(name: &str, state: InputKeyState) -> InteractiveInputEvent {
        InteractiveInputEvent::Key {
            key: name.into(),
            state,
            modifiers: Vec::new(),
            repeat: false,
        }
    }

    /// Expected desktop pointer arguments: the macOS driver needs the
    /// viewer's explicit foreground opt-in for the real pointer.
    fn desktop_pointer(mut expected: Value) -> Value {
        if cfg!(target_os = "macos") {
            expected["delivery_mode"] = json!("foreground");
        }
        expected
    }

    #[test]
    fn desktop_pointer_input_opts_into_the_real_pointer_on_macos_only() {
        let pointer = Value::Object(desktop_pointer_arguments());
        assert_eq!(pointer, desktop_pointer(json!({"scope": "desktop"})));
        // Keys keep the plain desktop scope.
        assert_eq!(
            Value::Object(desktop_arguments()),
            json!({"scope": "desktop"})
        );
    }

    fn hover_lease(tools: Arc<Recorded>) -> ToolInputLease {
        open(
            &display_target(),
            InteractiveDeliveryMode::PersistentForeground,
            unknown_window,
            |_| Ok(display()),
            Box::new(|| None),
            tools,
        )
        .unwrap()
        .with_desktop_hover()
    }

    /// The provider's window catalog, which never enumerates a display.
    fn unknown_window(target: &ProviderTargetId) -> Result<ToolInputTarget, ProviderError> {
        let native = crate::TargetCatalog::default().native(target)?;
        panic!("a display resolved to window {native:?}")
    }

    /// Regression: a Hyprland desktop stream's input was resolved through
    /// the window catalog, which never holds display targets, and every
    /// click failed with "provider target is unknown".
    #[test]
    fn desktop_stream_input_reaches_the_desktop_scope_tools() {
        let tools = Arc::new(Recorded::default());
        let lease = open(
            &display_target(),
            InteractiveDeliveryMode::PersistentForeground,
            unknown_window,
            |id| {
                assert_eq!(id, "Virtual-1");
                Ok(display())
            },
            Box::new(|| Some((4242, 77))),
            tools.clone(),
        )
        .expect("a desktop stream opens an input lease");
        let outcome = lease
            .dispatch(&batch(
                7,
                vec![
                    pointer(InputPointerPhase::Move, 0.5, 0.5),
                    pointer(InputPointerPhase::Down, 0.5, 0.5),
                    pointer(InputPointerPhase::Up, 0.5, 0.5),
                    InteractiveInputEvent::TextCommit { text: "hi".into() },
                    key("enter", InputKeyState::Down),
                    key("enter", InputKeyState::Up),
                    InteractiveInputEvent::Scroll {
                        x_normalized: 0.25,
                        y_normalized: 0.25,
                        delta_x: 0.0,
                        delta_y: 2.0,
                        phase: InputGesturePhase::None,
                        momentum_phase: InputGesturePhase::None,
                        precise: false,
                    },
                ],
            ))
            .expect("delivered");
        assert_eq!(outcome.through_sequence, 13);
        assert_eq!(outcome.event_count, 7);
        let calls = tools.0.lock().unwrap().clone();
        assert_eq!(
            calls,
            vec![
                (
                    "click".into(),
                    desktop_pointer(
                        json!({"scope": "desktop", "x": 640.0, "y": 400.0, "button": "left"})
                    )
                ),
                // Keys and text go to the focused window, in the foreground.
                (
                    "type_text".into(),
                    json!({
                        "pid": 4242, "window_id": 77, "delivery_mode": "foreground",
                        "_skip_window_change_detection": true, "text": "hi",
                    })
                ),
                (
                    "press_key".into(),
                    json!({
                        "pid": 4242, "window_id": 77, "delivery_mode": "foreground",
                        "_skip_window_change_detection": true, "key": "enter",
                    })
                ),
                (
                    "scroll".into(),
                    desktop_pointer(
                        json!({"scope": "desktop", "x": 320.0, "y": 200.0, "direction": "down", "amount": 2})
                    )
                ),
            ]
        );
    }

    #[test]
    fn a_viewers_double_click_reaches_the_click_tool_with_a_count() {
        let tools = Arc::new(Recorded::default());
        let lease = open(
            &display_target(),
            InteractiveDeliveryMode::PersistentForeground,
            unknown_window,
            |_| Ok(display()),
            Box::new(|| None),
            tools.clone(),
        )
        .unwrap();
        // The viewer sends the second press in its own batch, right after
        // the first.
        lease
            .dispatch(&batch(
                1,
                vec![
                    pointer(InputPointerPhase::Down, 0.5, 0.5),
                    pointer(InputPointerPhase::Up, 0.5, 0.5),
                ],
            ))
            .unwrap();
        lease
            .dispatch(&batch(
                3,
                vec![
                    pointer(InputPointerPhase::Down, 0.5, 0.5),
                    pointer(InputPointerPhase::Up, 0.5, 0.5),
                ],
            ))
            .unwrap();
        let calls = tools.0.lock().unwrap().clone();
        let click = json!({"scope": "desktop", "x": 640.0, "y": 400.0, "button": "left"});
        let mut double = click.clone();
        double["count"] = json!(2);
        assert_eq!(
            calls,
            vec![
                ("click".into(), desktop_pointer(click)),
                ("click".into(), desktop_pointer(double)),
            ]
        );
    }

    #[test]
    fn desktop_hover_preserves_gesture_order_and_scaled_monitor_origin() {
        let tools = Arc::new(Recorded::default());
        let mut monitor = display();
        monitor.scale_factor = 1.5;
        monitor.bounds = (-1600.0 / 1.5, -300.0 / 1.5, 1280.0 / 1.5, 800.0 / 1.5);
        let lease = open(
            &display_target(),
            InteractiveDeliveryMode::PersistentForeground,
            unknown_window,
            |_| Ok(monitor),
            Box::new(|| None),
            tools.clone(),
        )
        .unwrap()
        .with_desktop_hover();
        lease
            .dispatch(&batch(
                5,
                vec![
                    moved(0.25, 0.5),
                    key("escape", InputKeyState::Down),
                    pointer(InputPointerPhase::Down, 0.5, 0.5),
                    pointer(InputPointerPhase::Up, 0.5, 0.5),
                    moved(1.0, 1.0),
                ],
            ))
            .unwrap();
        assert_eq!(
            tools.0.lock().unwrap().clone(),
            vec![
                (
                    "click".into(),
                    desktop_pointer(
                        json!({"button":"none", "scope":"desktop", "x":-1280.0, "y":100.0})
                    )
                ),
                (
                    "press_key".into(),
                    json!({"scope":"desktop", "key":"escape"})
                ),
                (
                    "click".into(),
                    desktop_pointer(
                        json!({"scope":"desktop", "x":-960.0, "y":100.0, "button":"left"})
                    )
                ),
                (
                    "click".into(),
                    desktop_pointer(
                        json!({"button":"none", "scope":"desktop", "x":-321.0, "y":499.0})
                    )
                ),
            ]
        );
    }

    /// Regression: viewers send drag samples as button-less moves. Moving
    /// the real pointer for them would sweep it across the desktop with no
    /// button held, then jump back when the folded drag replays on release.
    #[test]
    fn desktop_hover_ignores_drag_samples_across_batches() {
        let tools = Arc::new(Recorded::default());
        let lease = hover_lease(tools.clone());
        for (first_sequence, events) in [
            (
                1,
                vec![
                    moved(0.25, 0.25),
                    pointer(InputPointerPhase::Down, 0.25, 0.25),
                ],
            ),
            (3, vec![moved(0.5, 0.5)]),
            (
                4,
                vec![pointer(InputPointerPhase::Up, 0.75, 0.75), moved(1.0, 1.0)],
            ),
        ] {
            lease.dispatch(&batch(first_sequence, events)).unwrap();
        }
        assert_eq!(
            tools.0.lock().unwrap().clone(),
            vec![
                (
                    "click".into(),
                    desktop_pointer(
                        json!({"button":"none", "scope":"desktop", "x":320.0, "y":200.0})
                    )
                ),
                (
                    "drag".into(),
                    desktop_pointer(json!({
                        "scope":"desktop", "from_x":320.0, "from_y":200.0,
                        "to_x":959.0, "to_y":599.0, "button":"left",
                    }))
                ),
                (
                    "click".into(),
                    desktop_pointer(
                        json!({"button":"none", "scope":"desktop", "x":1279.0, "y":799.0})
                    )
                ),
            ]
        );
    }

    #[test]
    fn desktop_hover_keeps_consecutive_scrolls_one_tool_call() {
        let tools = Arc::new(Recorded::default());
        let lease = hover_lease(tools.clone());
        lease
            .dispatch(&batch(
                1,
                vec![
                    wheel(0.25, 0.25, 1.0),
                    wheel(0.5, 0.5, 2.0),
                    moved(0.75, 0.75),
                    wheel(0.75, 0.75, 1.0),
                ],
            ))
            .unwrap();
        assert_eq!(
            tools.0.lock().unwrap().clone(),
            vec![
                (
                    "scroll".into(),
                    desktop_pointer(
                        json!({"scope":"desktop", "x":640.0, "y":400.0, "direction":"down", "amount":3})
                    )
                ),
                (
                    "click".into(),
                    desktop_pointer(
                        json!({"button":"none", "scope":"desktop", "x":959.0, "y":599.0})
                    )
                ),
                (
                    "scroll".into(),
                    desktop_pointer(
                        json!({"scope":"desktop", "x":959.0, "y":599.0, "direction":"down", "amount":1})
                    )
                ),
            ]
        );
    }

    /// Regression (#5344): Super+W from an Omarchy viewer reached the focused
    /// window as a plain `w`. The window-addressed key goes straight to the
    /// client's keyboard, past the compositor's key bindings; a Super chord
    /// has to arrive through the desktop scope, as a physical keyboard's does.
    #[test]
    fn desktop_super_chords_reach_the_compositor_through_the_desktop_scope() {
        let tools = Arc::new(Recorded::default());
        let lease = open(
            &display_target(),
            InteractiveDeliveryMode::PersistentForeground,
            unknown_window,
            |_| Ok(display()),
            Box::new(|| Some((4242, 77))),
            tools.clone(),
        )
        .unwrap();
        let chord = |key: &str, modifiers| InteractiveInputEvent::Key {
            key: key.into(),
            state: InputKeyState::Down,
            modifiers,
            repeat: false,
        };
        lease
            .dispatch(&batch(
                0,
                vec![
                    chord("w", vec![cua_media_protocol::InputModifier::Command]),
                    chord(
                        "w",
                        vec![
                            cua_media_protocol::InputModifier::Command,
                            cua_media_protocol::InputModifier::Shift,
                        ],
                    ),
                    chord("w", vec![cua_media_protocol::InputModifier::Control]),
                ],
            ))
            .unwrap();
        assert_eq!(
            tools.0.lock().unwrap().clone(),
            vec![
                (
                    "press_key".into(),
                    json!({"scope": "desktop", "key": "w", "modifiers": ["super"]})
                ),
                (
                    "press_key".into(),
                    json!({"scope": "desktop", "key": "w", "modifiers": ["super", "shift"]})
                ),
                // Other chords keep the focused window's verified route.
                (
                    "press_key".into(),
                    json!({
                        "pid": 4242, "window_id": 77, "delivery_mode": "foreground",
                        "_skip_window_change_detection": true, "key": "w",
                        "modifiers": ["ctrl"],
                    })
                ),
            ]
        );
    }

    #[test]
    fn desktop_keys_without_a_focused_window_use_the_desktop_scope() {
        let tools = Arc::new(Recorded::default());
        let lease = open(
            &display_target(),
            InteractiveDeliveryMode::PersistentForeground,
            unknown_window,
            |_| Ok(display()),
            Box::new(|| None),
            tools.clone(),
        )
        .unwrap();
        lease
            .dispatch(&batch(
                0,
                vec![
                    key("escape", InputKeyState::Down),
                    InteractiveInputEvent::TextCommit { text: "x".into() },
                ],
            ))
            .unwrap();
        assert_eq!(
            tools.0.lock().unwrap().clone(),
            vec![
                (
                    "press_key".into(),
                    json!({"scope": "desktop", "key": "escape"})
                ),
                ("type_text".into(), json!({"scope": "desktop", "text": "x"})),
            ]
        );
    }

    #[test]
    fn desktop_background_input_is_refused_like_x11_and_macos() {
        let error = open(
            &display_target(),
            InteractiveDeliveryMode::Background,
            unknown_window,
            |_| Ok(display()),
            Box::new(|| None),
            Arc::new(Recorded::default()),
        )
        .err()
        .expect("refused");
        assert_eq!(error.code, ProviderErrorCode::WouldRequireActivation);
    }

    #[test]
    fn window_stream_input_addresses_the_window_in_background() {
        let tools = Arc::new(Recorded::default());
        let lease = open(
            &window_target(),
            InteractiveDeliveryMode::Background,
            |_| {
                Ok(ToolInputTarget::Window {
                    pid: 4242,
                    window_id: 77,
                    extent: Box::new(|| Some((801, 601))),
                })
            },
            |_| panic!("a window target is not a display"),
            Box::new(|| panic!("a window's keys go to the window")),
            tools.clone(),
        )
        .expect("a window stream opens an input lease");
        lease
            .dispatch(&batch(
                0,
                vec![
                    pointer(InputPointerPhase::Down, 0.25, 0.5),
                    pointer(InputPointerPhase::Move, 0.5, 0.5),
                ],
            ))
            .unwrap();
        // The drag completes in a later batch.
        lease
            .dispatch(&batch(2, vec![pointer(InputPointerPhase::Up, 0.75, 0.5)]))
            .unwrap();
        lease
            .dispatch(&batch(
                3,
                vec![InteractiveInputEvent::Key {
                    key: "c".into(),
                    state: InputKeyState::Down,
                    modifiers: vec![cua_media_protocol::InputModifier::Control],
                    repeat: false,
                }],
            ))
            .unwrap();
        let calls = tools.0.lock().unwrap().clone();
        let window = |extra: Value| {
            let mut arguments = json!({
                "pid": 4242,
                "window_id": 77,
                "delivery_mode": "background",
                "_skip_window_change_detection": true,
            });
            arguments
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            arguments
        };
        assert_eq!(
            calls,
            vec![
                (
                    "drag".into(),
                    window(json!({
                        "from_x": 200.0, "from_y": 300.0, "to_x": 600.0, "to_y": 300.0,
                        "button": "left",
                    }))
                ),
                (
                    "press_key".into(),
                    window(json!({"key": "c", "modifiers": ["ctrl"]}))
                ),
            ]
        );
    }

    #[test]
    fn a_window_without_pixel_geometry_is_unavailable_not_misaddressed() {
        let tools = Arc::new(Recorded::default());
        let lease = open(
            &window_target(),
            InteractiveDeliveryMode::Background,
            |_| {
                Ok(ToolInputTarget::Window {
                    pid: 1,
                    window_id: 2,
                    extent: Box::new(|| None),
                })
            },
            |_| unreachable!(),
            Box::new(|| None),
            tools.clone(),
        )
        .unwrap();
        let error = lease
            .dispatch(&batch(0, vec![pointer(InputPointerPhase::Down, 0.5, 0.5)]))
            .expect_err("no geometry");
        assert_eq!(error.code, ProviderErrorCode::TargetUnavailable);
        assert!(tools.0.lock().unwrap().is_empty());
    }
}
