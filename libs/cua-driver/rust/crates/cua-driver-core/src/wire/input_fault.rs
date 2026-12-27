// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What a refused input tells the caller: a stable `code`, whether anything
//! was sent, a sentence, and the way on.

use crate::{
    background_input::BackgroundRefusal,
    os_backend::{
        AxWrite, BadArgument, Blocked, Caution, Cover, Disabled, Event, FileName, Injection,
        InputFault, KeyForwarder, NoBackground, NoForeground, PixelPoint, RaisingMenu, SeatReply,
        Setup, Silent, Unreachable, Withheld, WriteRoute,
    },
    protocol::{Content, ToolResult},
    unfocused_text::{unfocused_text_words, UntargetedTextRefusal},
};
use serde_json::{json, Value};

const FOREGROUND: &str = "Retry this action with delivery_mode:\"foreground\".";
const SNAPSHOT: &str = "Call get_window_state again and act on the new snapshot.";

/// A message and the object published beside it.
pub(crate) struct Words {
    pub text: String,
    pub fields: Value,
}

impl Words {
    fn new(code: &str, effect: &str, text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            fields: json!({"code": code, "effect": effect}),
        }
    }

    /// Nothing was sent.
    fn refused(code: &str, text: impl Into<String>) -> Self {
        Self::new(code, "refused", text)
    }

    /// Older clients read the code and the message in a `refusal` object.
    fn legacy(mut self) -> Self {
        self.fields["status"] = json!("refused");
        self.fields["refusal"] = json!({"code": self.fields["code"], "message": self.text});
        self
    }

    /// Publish `value`, unless it is null.
    fn with(mut self, field: &str, value: impl Into<Value>) -> Self {
        let value = value.into();
        if !value.is_null() {
            self.fields[field] = value;
        }
        self
    }

    fn target(self, pid: u32, window: Option<u64>) -> Self {
        self.with("pid", pid).with("window_id", window)
    }

    fn recommend(self, route: &str, reason: impl Into<String>) -> Self {
        let escalation = json!({"recommended": route, "reason": reason.into()});
        self.with("escalation", escalation)
    }

    /// The foreground reaches the target where the background can't.
    fn foreground(self, reason: impl Into<String>) -> Self {
        self.with("suggestion", FOREGROUND)
            .recommend("foreground", reason)
    }

    /// The way on, said and published.
    fn hint(mut self, hint: impl Into<String>) -> Self {
        let hint = hint.into();
        self.text = format!("{} {hint}", self.text);
        self.with("hint", hint)
    }
}

fn event_name(event: Event) -> &'static str {
    match event {
        Event::Click => "mouse_click",
        Event::Drag => "mouse_drag",
        Event::Scroll => "mouse_scroll",
        Event::Move => "pointer_move",
        Event::Key => "keystroke",
        Event::KeyCombo => "key_combo",
        Event::Text => "text_input",
    }
}

fn argument(bad: &BadArgument) -> Words {
    let text = match bad {
        BadArgument::CaptureWithDesktopFrame => "click.capture_id cannot be combined with desktop-frame coordinates; use coordinates from the published capture.".into(),
        BadArgument::CaptureWithDebugImage => "click.capture_id is incompatible with debug_image_out; pass coordinates from the exact source capture directly.".into(),
        BadArgument::DebugImageNeedsWindow => "debug_image_out requires window_id.".into(),
        BadArgument::WindowIdOutOfRange => "window_id is out of range for this OS.".into(),
        BadArgument::NoWindow { pid } => format!("No windows found for pid {pid}. Provide window_id."),
        BadArgument::WindowIdRequired { tool } => {
            let text = format!("{tool} needs window_id here: the input is addressed to one exact window. Read it from list_windows or get_window_state and retry.");
            return Words::refused("window_id_required", text);
        }
        BadArgument::ElementRequired { tool } => format!("{tool} requires element_token to address the target element."),
        BadArgument::ElementOrPointRequired { tool } => format!("{tool}: provide either element_token or window_id with x and y."),
        BadArgument::ElementAction { index, action, why } => format!("action \"{action}\" is not available on element [{index}]: {why}."),
        BadArgument::KeyChord(chord) => format!("\"{chord}\" is not a key with modifiers."),
    };
    Words::refused("invalid_arguments", text)
}

fn unreachable(tool: &str, why: &Unreachable) -> Words {
    match why {
        Unreachable::Gone { index, detail } => {
            let what = index.map_or("the element".to_owned(), |index| format!("element [{index}]"));
            let text = format!("{tool}: stale_element_token: {what} is no longer present ({detail}). {SNAPSHOT}");
            Words::new("stale_element_token", "none", text).legacy()
        }
        Unreachable::BehindSheet => Words::refused("stale_element_token", "An attached sheet blocks this element, or its ancestry could not be read. Call get_window_state and target the sheet.").legacy(),
        Unreachable::Changed => Words::refused("stale_element_token", crate::element_token::STALE_TOKEN_ERROR).legacy(),
        Unreachable::PointChanged { at: (x, y) } => {
            let text = format!("The control at ({x},{y}) is not the one that was there when this call began. No input was sent. {SNAPSHOT}");
            Words::refused("element_not_visible", text).legacy()
        }
        Unreachable::ScopeUnproven { window, reason } => {
            let text = format!("{tool}: the element's membership in window_id {window} is unproven ({reason}). {SNAPSHOT}");
            Words::refused("window_scope_unproven", text).legacy()
        }
        Unreachable::OutOfView { index, at: (x, y), verb } => {
            let text = format!("Element [{index}] resolves to ({x},{y}) but is not visible there, so {verb} would land on whatever covers that point. Scroll it into view or make the window larger, then call get_window_state again.");
            Words::refused("element_not_visible", text).legacy()
        }
        Unreachable::ReadWhileMinimized { index, at: (x, y) } => {
            let text = format!("Element [{index}] resolves to ({x},{y}), which was read while its window was minimized. {SNAPSHOT}");
            Words::refused("element_not_visible", text).legacy()
        }
        Unreachable::WindowMinimized { index, verb } => {
            let text = format!("refused (window_minimized): element [{index}] is in a minimized window, so {verb} it would have no visible effect. Nothing was sent. Restore the window with bring_to_front if the user allows it, then retry.");
            Words::refused("window_minimized", text).legacy()
        }
        // No hint to press a nearby pixel: that would go around the obstruction.
        Unreachable::PointOwned { index, at: (x, y), owner } => {
            let text = format!("{tool}: element [{index}]'s frame is at ({x},{y}), but {owner} owns that screen point. No click was sent. Look at the obstruction before retrying, and don't guess another pixel of the covered control.");
            Words::new("element_bounds_unavailable", "none", text)
                .with("element_index", *index)
                .with("reason", "point_owned_by_another_element")
                .with("owner", owner.as_str())
        }
        Unreachable::NoBounds { index, reason, action_error } => {
            let tried = action_error.as_ref().map(|error| format!(" and its accessibility action failed ({error})")).unwrap_or_default();
            let text = format!("{tool}: element [{index}] has no usable on-screen bounds ({reason}){tried}; no pointer input was sent.");
            Words::new("element_bounds_unavailable", "none", text)
                .hint("Open the menu that holds it first, call get_window_state again, or click by pixel from a screenshot.")
                .with("element_index", *index)
                .with("reason", reason.as_str())
                .with("ax_error", action_error.clone())
        }
    }
}

fn silent(tool: &str, why: &Silent) -> Words {
    let what = match why {
        Silent::Window { window, within } => format!(
            "Window {window} did not answer within {} s",
            within.as_secs()
        ),
        Silent::Enabled => "The element did not answer whether it is enabled".into(),
        Silent::ScrollIntoView { index } => {
            format!("Element [{index}] did not answer whether it scrolled into view")
        }
        Silent::Read { detail } | Silent::Action { detail } => detail.clone(),
    };
    match why {
        Silent::Action { .. } => Words::new("ax_timeout", "unknown", format!("{tool}: {what}")),
        _ => Words::refused(
            "app_unresponsive",
            format!("{what}, so {tool} sent no input. Retry once the app responds."),
        )
        .legacy(),
    }
}

fn occluded(
    event: Event,
    window: u64,
    pid: Option<u32>,
    (x, y): (f64, f64),
    same_app: bool,
    by: &Cover,
) -> Words {
    let app = by.app.as_deref().filter(|app| !app.is_empty());
    let title = by.title.as_deref().filter(|title| !title.is_empty());
    let name = app
        .or(title)
        .map(|name| format!(" ({name})"))
        .unwrap_or_default();
    let owner = if same_app {
        "another window of this app"
    } else {
        "another app's window"
    };
    let text = format!("The point ({x:.0}, {y:.0}) of window {window} is under window {}{name}, {owner}, so nothing was sent.", by.window);
    let hint = if same_app {
        let read = by.host.unwrap_or(by.window);
        format!("Act on its item by element_token from get_window_state with window_id {read}, dismiss it, or use delivery_mode:\"foreground\".")
    } else if event == Event::Move {
        "Call bring_to_front first only if the user allows the window to come forward, then retry."
            .into()
    } else {
        "Act on the element by its element_token, or retry with delivery_mode:\"foreground\" if the user allows it.".into()
    };
    let bounds = by
        .bounds
        .map(|[x, y, width, height]| json!({"x": x, "y": y, "width": width, "height": height}));
    Words::refused("target_occluded", text)
        .hint(hint)
        .target(pid.unwrap_or_default(), Some(window))
        .with("event_kind", event_name(event))
        .with("target_window", window)
        .with("screen_point", json!([x, y]))
        .with("covering_window", by.window)
        .with("covering_pid", by.pid)
        .with("covering_app", app)
        .with("covering_title", title)
        .with("covering_layer", by.layer)
        .with("covering_bounds", bounds)
        .with("covering_ax_host_window", by.host)
}

fn gate(pid: u32, window: u64, refusal: &BackgroundRefusal, key_window: Option<u64>) -> Words {
    let mut text = format!(
        "Background input refused ({}): {}",
        refusal.code, refusal.reason
    );
    if let Some(key) = key_window {
        text.push_str(&format!("{} The app's key window is {key}. For an app-wide command, retry in the background with window_id {key}; use delivery_mode:\"foreground\" only for a command about the requested window's own document.", if text.ends_with('.') { "" } else { "." }));
    }
    let words = Words::refused(refusal.code, text)
        .target(pid, Some(window))
        .with("key_window_id", key_window)
        .with("reason", refusal.reason.as_str());
    match refusal.advice {
        Some(route) => words.recommend(route, refusal.reason.as_str()),
        None => words,
    }
}

fn setup_hint(setup: Setup) -> &'static str {
    match setup {
        Setup::Uinput => "Background keyboard delivery on X11 needs a virtual master keyboard fed by a uinput device. Grant this process access to /dev/uinput (modprobe uinput; chmod 0666 /dev/uinput, or add the driver's user to the 'input' group and restart it) and retry. Xvfb and Xtigervnc cannot hot-add input devices, so the route is unavailable there.",
        Setup::AccessibilityBus => "AT-SPI is unavailable. Start the accessibility bus (at-spi2-core) in this session, then retry.",
    }
}

fn no_background(why: &NoBackground) -> Words {
    const CODE: &str = "background_unavailable";
    match why {
        NoBackground::Modifiers { event } => {
            let gesture = if *event == Event::Drag { "drag" } else { "click" };
            Words::refused(CODE, format!("{gesture} modifiers require delivery_mode:\"foreground\" and window_id: background input cannot carry live modifier keys, so nothing was sent."))
                .foreground("only real input lets the target see the modifiers held")
        }
        NoBackground::Dropped { class, event } => {
            let name = event_name(*event);
            Words::refused(CODE, format!("Background delivery is not available for window class '{class}' and {name}: the surface drops it. Act on the element by its element_token from get_window_state if it has one, or retry with delivery_mode:\"foreground\"; Cua Driver activates the target for the action and gives the foreground back."))
                .foreground("background input is dropped by this surface")
                .with("target_class", class.as_str())
                .with("event_kind", name)
        }
        NoBackground::Injection { class, event, cause, why, begun } => {
            let code = match why {
                Injection::Failed => CODE,
                Injection::Occluded => "background_occluded",
                Injection::Uipi => "background_uipi_blocked",
            };
            let text = format!("Background delivery did not work for window class '{class}' ({cause}). Act on the element by its element_token from get_window_state if it has one, or retry with delivery_mode:\"foreground\".");
            let effect = if *begun { "unverifiable" } else { "refused" };
            let words = Words::new(code, effect, text)
                .with("target_class", class.as_str())
                .with("event_kind", event_name(*event))
                .with("cause", cause.as_str());
            // Windows blocks real input to a higher integrity level as well.
            match (why, event) {
                (Injection::Uipi, Event::KeyCombo) => words,
                _ => words.foreground("background input could not be delivered to this point"),
            }
        }
        NoBackground::ChromiumOccluded { class } => {
            let way = "Uncover the target window, then retry.";
            Words::refused("background_occluded", format!("The Chromium window (class '{class}') is covered, minimized, hidden or off-monitor, so Chromium would silently drop the write. No input was sent."))
                .hint(way)
                .with("suggestion", way)
                .with("target_class", class.as_str())
        }
        NoBackground::XamlChord { class, keys, cause } => {
            Words::refused(CODE, format!("Background delivery of {keys} is not available on this XAML target: {cause}. It ignores posted keys. Retry with delivery_mode:\"foreground\", or click the matching element from get_window_state."))
                .foreground("this XAML target exposes no element for the chord")
                .with("target_class", class.as_str())
                .with("event_kind", event_name(Event::KeyCombo))
                .with("cause", cause.as_str())
        }
        NoBackground::ActivationGuard { cause } => {
            Words::refused(CODE, format!("Background input refused: {cause}. No input was sent."))
                .foreground(cause.as_str())
                .with("suggestion", "Check the current window before retrying.")
        }
        NoBackground::ClickUnanswered { status } => {
            Words::new(CODE, "unverifiable", format!("The accessibility click got no answer ({status}), and no fallback was sent. The click effect is unknown: read the window before another action. If the app does not recover, retry with delivery_mode:\"foreground\"."))
                .foreground(format!("the accessibility provider gave no answer ({status})"))
                .with("uia_status", status.as_str())
                .with("verified", false)
        }
        NoBackground::DialogButton { reason } => {
            Words::refused(CODE, format!("Could not prepare the background dialog button: {reason}. No click was sent; read the window with get_window_state, then retry."))
                .foreground(reason.as_str())
        }
        NoBackground::EarlierCallFailed { index, calls, cause, sending } => {
            let calls: Vec<String> = calls.iter().map(|call| format!("{call:?}")).collect();
            let names = calls.join(", ");
            let shown = cause.as_deref().unwrap_or(if *sending { "send error" } else { "refusal" });
            let ended = if *sending { "fallback click did not complete" } else { "fallback was refused and not sent" };
            Words::new(CODE, "unverifiable", format!("Element [{index}]'s {ended} ({shown}) after an earlier pattern call failed ({names}). The click effect is unknown; read the window and check the target before another action."))
                .with("reason", "earlier_call_failed")
                .with("verified", false)
                .with("failed_calls", json!(calls))
                .with("cause_code", cause.clone())
        }
        NoBackground::UnfocusedText { window, class, why } => unfocused(*window, class, *why),
        NoBackground::NoActuator { detail, no_foreground, setup } => {
            let base = format!("Background delivery is not available: {detail}. Act on the element by its element_token from get_window_state if it has one.");
            let hint = setup.iter().map(|&setup| setup_hint(setup)).collect::<Vec<_>>().join(" ");
            let words = match no_foreground {
                None => Words::refused(CODE, format!("{base} Retry this action with delivery_mode:\"foreground\" otherwise; Cua Driver activates the target window, confirms that it holds the input focus, and sends real input to it."))
                    .foreground("background input is unavailable on this surface"),
                Some(why) => Words::refused(CODE, base)
                    .with("suggestion", format!("Act on the element by its element_token from get_window_state if it has one; foreground delivery is also unavailable ({why}).")),
            };
            let words = words.with("detail", detail.as_str());
            if hint.is_empty() { words } else { words.hint(hint) }
        }
        NoBackground::Seat { detail } => Words::refused(CODE, format!("The agent seat cannot carry this request: {detail}."))
            .with("ok", false)
            .with("reason", "unsupported_operation")
            .with("detail", detail.as_str())
            .with("route", "synthetic_events")
            .with("verified", false),
        NoBackground::Toolkit { pid, name, why, event } => {
            Words::refused(CODE, format!("Background pointer input is not available for pid {pid}: its {name} toolkit {why}. Act on the element by its element_token from get_window_state if it has one, or retry with delivery_mode:\"foreground\"; Cua Driver activates the window and moves the real pointer to the target."))
                .foreground(format!("the {name} toolkit {why}"))
                .with("event_kind", event_name(*event))
                .with("reason", "pointer_reading_toolkit")
                .with("toolkit", *name)
        }
        NoBackground::WindowServerConnection { pid, window, status } => {
            let hint = "This daemon runs without its own app-bundle identity (a bare `cua-driver serve`), so macOS gives it no valid WindowServer connection and every no-raise focus step fails. Run the app-bundle daemon: `cua-driver permissions grant`.";
            Words::refused(CODE, format!("Background input is not available for pid {pid}: the WindowServer connection is invalid (status {status})."))
                .hint(hint)
                .foreground("no-raise focus needs a valid WindowServer connection; run the app-bundle daemon")
                .target(*pid, *window)
                .with("reason", "windowserver_connection_invalid")
                .with("status", *status)
        }
        NoBackground::MenuWouldRaise { pid, window, target, menu, doing, current } => {
            let (reason, what, route) = match menu {
                RaisingMenu::Choose { .. } => ("popup_menu_would_raise_window", "needs its menu open", "If the user agrees to this window coming forward, call bring_to_front for it, then set_value again."),
                RaisingMenu::Open => ("popup_menu_would_raise_window", "opens its menu", "To choose an item, call set_value(element_token, \"<item title>\") instead: it never opens the menu, and says when the item can't be chosen. If the user agrees to this window coming forward, call bring_to_front for it first."),
                RaisingMenu::Context => ("context_menu_would_raise_window", "opens a context menu", "Use the same command from the app's menu bar (invoke_menu) or its keyboard shortcut instead. If the user agrees to this window coming forward, call bring_to_front for it first."),
            };
            let now = current.as_ref().map(|value| format!(" Its current value is \"{value}\".")).unwrap_or_default();
            Words::refused(CODE, format!("Not changed: {doing} on {target} {what}, which would bring this window above the user's. Nothing was sent.{now} {route}"))
                .foreground("a menu opened in the background raises its window above the user's window")
                .with("suggestion", route)
                .target(*pid, Some(*window))
                .with("reason", reason)
                .with("current_value", current.clone())
                .with("type_select", match menu {
                    RaisingMenu::Choose { type_select } => *type_select,
                    _ => None,
                })
        }
        NoBackground::MenuItem { reason } => Words::refused(CODE, format!("{reason}. The OS keeps this menu item disabled while the app is behind the user's window, and its shortcut with it. If the user allows it, call bring_to_front for this window and then invoke_menu again, or send the shortcut with press_key and delivery_mode:\"foreground\". Otherwise use the control in the window.")).legacy(),
        NoBackground::WebSelect { pid, window, target, current } => {
            Words::refused("select_menu_would_raise_window", format!("Not opened: {target} is a web dropdown (<select>), and its menu would bring the browser above the user's window. Nothing was sent. Its current value is \"{current}\". Choose an option with set_value(element_token, \"<option text>\"), which never opens the menu. Open it with delivery_mode:\"foreground\" only if the user agreed to the browser coming forward."))
                .target(*pid, Some(*window))
                .with("current_value", current.as_str())
                .recommend("set_value", "a background <select> is chosen with set_value; opening its menu would raise the browser window")
        }
        NoBackground::ElectronDrag { reason } => Words::refused(CODE, format!("This Electron window takes no background drag from outside, and its main process could not send one ({reason}). Use a route that is not a drag, or retry with delivery_mode:\"foreground\" if the user allows it."))
            .foreground("the Electron app's main process could not take the drag")
            .with("event_kind", event_name(Event::Drag))
            .with("reason", "electron_main_process_unavailable")
            .with("requires", json!(["delivery_mode:foreground", "window_id"])),
        NoBackground::DragSession { pid, window } => Words::new(CODE, "no_drop", format!("The background drag in pid {pid} window {window} became a drag-and-drop session, which did not end at the drop point, so the drop did not land there. Look for a route that is not a drag (a Move Up/Down command, a context menu, cut and paste). If the drag is the only route and the user allows the window to come forward, retry with delivery_mode:\"foreground\"."))
            .foreground("drag-and-drop sessions follow the hardware pointer on macOS")
            .with("event_kind", event_name(Event::Drag))
            .with("reason", "drag_and_drop_session")
            .with("requires", json!(["delivery_mode:foreground", "window_id"])),
        NoBackground::ElectronScroll => Words::refused(CODE, "Not scrolled: this Chromium or Electron window drops background wheel events and keystrokes, so nothing was sent.")
            .foreground("Electron and Chromium windows drop background wheel events and keystrokes on macOS")
            .hint("Scroll the page with the browser tool (CDP), or find the item with a get_window_state query and act on it by element_token. Use delivery_mode:\"foreground\" only if the user allows the window to come forward.")
            .with("suggestion", "Scroll the page with the browser tool (CDP), or find the item with a get_window_state query and act on it by element_token."),
        NoBackground::PointFocus { detail } => Words::refused(CODE, format!("The point could not be focused in the background: {detail}. Use the field's element_token from get_window_state, or delivery_mode:\"foreground\" if the user allows it.")),
    }
}

fn unfocused(window: u64, class: &str, why: UntargetedTextRefusal) -> Words {
    let (reason, text, suggestion, foreground, usable) = unfocused_text_words(class, why);
    Words::refused("background_unavailable", text)
        .foreground(foreground)
        .with("suggestion", suggestion)
        .with("window_id", window)
        .with("target_class", class)
        .with("event_kind", event_name(Event::Text))
        .with("reason", reason)
        .with("usable_text_controls", usable)
}

fn foreground(why: NoForeground, detail: &str, window: Option<u64>, restored: bool) -> Words {
    let (code, effect, next) = match why {
        NoForeground::Refused => ("foreground_unavailable", "refused", "Call bring_to_front on the window (or its modal dialog), confirm with get_window_state, then retry."),
        NoForeground::TimedOut => ("foreground_timeout", "none", "Take a screenshot (get_desktop_state) to confirm the desktop is responsive, then retry once."),
        NoForeground::Changed => ("foreground_changed", "unverifiable", "Input was sent: read the window before another action."),
        NoForeground::Stalled => ("input_delivery_stalled", "unverifiable", "Input was sent: read the window before another action."),
        NoForeground::TextStalled => ("text_delivery_stalled", "unverifiable", "Part of the text may have landed: read the field before typing more."),
    };
    let words = Words::new(code, effect, format!("{code}: {detail}"))
        .with("detail", detail)
        .with("suggestion", next)
        .with("window_id", window);
    if restored {
        words
    } else {
        words.with("foreground_restored", false)
    }
}

fn seat(reply: &SeatReply) -> Words {
    let unavailable = if reply.foreground {
        "foreground_unavailable"
    } else {
        "background_unavailable"
    };
    let code = if reply.reason == "stale_geometry" {
        "stale_observation"
    } else {
        unavailable
    };
    let partial = reply.acknowledged.filter(|count| *count > 0);
    let effect = match (partial, reply.unknown) {
        (Some(_), _) => "partial",
        (None, true) => "unverifiable",
        (None, false) => "refused",
    };
    let words = Words::new(
        code,
        effect,
        format!("{code} ({}): {}", reply.reason, reply.detail),
    )
    .with("ok", false)
    .with("reason", reply.reason.as_str())
    .with("detail", reply.detail.as_str())
    .with(
        "route",
        if reply.foreground {
            "global_input"
        } else {
            "synthetic_events"
        },
    )
    .with("verified", false)
    .with(
        "delivery",
        partial.map(|count| json!({"delivered_count": count})),
    );
    if !reply.foreground && reply.reason.starts_with("client_") {
        words.hint("This app does not take background pointer or key input on Hyprland's agent seats. Use element_token (accessibility actions), the browser tools for a browser page, or delivery_mode:\"foreground\".")
    } else {
        words
    }
}

fn text_budget(
    chars: usize,
    estimated: u64,
    budget: u64,
    per_char: u64,
    chunk: usize,
    ax: AxWrite,
) -> Words {
    let unread = ax == AxWrite::Unverifiable;
    let tail = if unread {
        "The accessibility write before it could not be observed, so read the target before retrying.".to_owned()
    } else {
        format!("Retry in chunks of at most {chunk} characters.")
    };
    let text = format!("type_text sent no keys: {chars} characters need about {estimated} ms at {per_char} ms each, over the {budget} ms budget. {tail}");
    let words = Words::new(
        "type_text_synthesis_budget_exceeded",
        if unread { "indeterminate" } else { "refused" },
        text,
    )
    .with("requested_chars", chars)
    .with("estimated_duration_ms", estimated)
    .with("synthesis_budget_ms", budget)
    .with("per_character_ms", per_char)
    .with("max_chunk_chars", chunk)
    .with("synthesized_chars", 0)
    .with(
        "atomic_ax_effect",
        match ax {
            AxWrite::NotTried => "not_attempted",
            AxWrite::Rejected => "rejected",
            AxWrite::Unchanged => "unchanged",
            AxWrite::Unverifiable => "unverifiable",
        },
    )
    .with("retryable", !unread)
    .recommend(if unread { "get_window_state" } else { "chunk" }, tail);
    if unread {
        words
    } else {
        words
            .with("delivered_chars", 0)
            .with("retry_from_character", 0)
    }
}

fn file_name(pid: u32, window: u64, why: &FileName) -> Words {
    const CODE: &str = "file_name_needs_rename";
    let words = match why {
        FileName::ListRow => Words::refused(CODE, "set_value refused (file_name_needs_rename): this is a file's name as the list shows it, and writing it would not rename the file. Click the element to select the item, then with Finder in front send press_key return, press_key cmd+a, type_text the full new name, and press_key return, each with scope:\"desktop\". Then check the new name in a fresh get_window_state."),
        FileName::GetInfo => Words::refused(CODE, "set_value refused (file_name_needs_rename): this is the Name & Extension field of Finder's Get Info window, and writing it would not rename the file. Call set_value with the new name on the file's name cell in a Finder window that lists it. Otherwise click the field's centre in a fresh screenshot, press_key cmd+a, type_text the full new name with its extension, and press_key return, each with delivery_mode:\"foreground\" on this window. Then check the new name in a fresh listing."),
        FileName::Rename { old, cause, reason, indeterminate } => {
            let code = if *cause == "automation_consent_required" { *cause } else { CODE };
            let words = if *indeterminate {
                Words::new(code, "indeterminate", format!("set_value could not confirm the rename of \"{old}\" ({code}, {cause}: {reason}). It may have reached Finder. Read the item's name in a fresh get_window_state before renaming again."))
            } else {
                Words::refused(code, format!("set_value refused ({code}): renaming \"{old}\" through Finder did not complete ({cause}: {reason}). The file keeps its name; nothing else was sent."))
            };
            words.with("cause", *cause).with("reason", reason.as_str())
        }
    };
    words.target(pid, Some(window))
}

pub(crate) fn input_fault(fault: &InputFault) -> Words {
    match fault {
        InputFault::Native(message) => Words { text: message.clone(), fields: json!({}) },
        InputFault::Argument(bad) => argument(bad),
        InputFault::Capture { code, detail, hint } => {
            let words = Words::refused(code, format!("Capture-bound click refused: {detail}.")).with("detail", detail.as_str());
            match hint {
                Some(hint) => words.hint(hint.as_str()),
                None => words,
            }
        }
        InputFault::Element { tool, why } => unreachable(tool, why),
        InputFault::Disabled { tool, pid, window, why } => {
            let what = if *why == Disabled::ElementOrWindow { "the target or its window is disabled" } else { "the target reports that it is not enabled" };
            let words = Words::refused("element_disabled", format!("Refused {tool}: {what}, so the app would ignore it. Nothing was sent. Check a new snapshot for a modal dialog, and act once the element is enabled."))
                .target(*pid, *window)
                .with("action", *tool);
            if *why == Disabled::WhileInBackground {
                words.foreground("the app is in the background, which disables some controls")
            } else {
                words
            }
        }
        InputFault::Silent { tool, why } => silent(tool, why),
        InputFault::Occluded { event, window, pid, screen, same_app, by } => occluded(*event, *window, *pid, *screen, *same_app, by),
        InputFault::PointOutside { window, screen, at, bounds: [x, y, width, height] } => {
            Words::refused("point_outside_window", format!("The point ({}, {}) lies outside window {window}'s {width}×{height} frame, so nothing was sent.", at.0, at.1))
                .hint("Read the coordinates from a fresh get_window_state screenshot.")
                .with("target_window", *window)
                .with("screen_point", json!([screen.0, screen.1]))
                .with("window_point", json!([at.0, at.1]))
                .with("window_bounds", json!({"x": x, "y": y, "width": width, "height": height}))
        }
        InputFault::WindowOwner { pid, window, owner } => {
            let (code, text) = match owner {
                None => ("window_not_found", format!("window_id {window} is closed, stale or invalid")),
                Some((owner, app)) => {
                    let app = app.as_ref().map(|app| format!(" ({app})")).unwrap_or_default();
                    ("window_pid_mismatch", format!("window_id {window} is owned by pid {owner}{app}, not pid {pid}"))
                }
            };
            let (owner, app) = owner.clone().unzip();
            Words::refused(code, format!("{text}; call list_windows for a current pid and window_id"))
                .target(*pid, Some(*window))
                .with("dispatched", false)
                .with("owner_pid", owner)
                .with("owner_app_name", app.flatten())
        }
        InputFault::Gate { pid, window, refusal, key_window } => gate(*pid, *window, refusal, *key_window),
        InputFault::Background(why) => no_background(why),
        InputFault::Foreground { why, detail, window, restored } => foreground(*why, detail, *window, *restored),
        InputFault::NoForegroundRoute { detail, way } => Words::refused("foreground_unavailable", format!("foreground_unavailable: {detail}"))
            .with("detail", detail.as_str())
            .with("suggestion", way.as_str()),
        InputFault::Seat(reply) => seat(reply),
        InputFault::Lost { cause, record } => {
            let public = record.public_result().ok().and_then(|result| serde_json::to_value(result).ok());
            let text = format!("The input was sent, but {cause}. Whether it took effect is unknown: read the window (get_window_state or a screenshot) before sending it again.");
            Words { text, fields: public.unwrap_or_else(|| json!({"effect": "unverifiable"})) }
        }
        InputFault::WindowServerBusy { pid, window, reason } => Words::refused("windowserver_busy", format!("Background input refused (windowserver_busy): {reason}"))
            .target(*pid, Some(*window))
            .with("retryable", true)
            .with("reason", reason.as_str()),
        InputFault::FocusUnconfirmed { detail } => Words::refused("target_focus_unconfirmed", detail.as_str())
            .with("dispatched", false)
            .with("message", detail.as_str()),
        InputFault::KeyboardGrabbed { popup, detail, owner } => Words::refused("popup_keyboard_grab", format!("{detail}."))
            .hint("Choose an item of the popup by element_token, or close it with Escape and delivery_mode:\"foreground\", then retry.")
            .with("verified", false)
            .with("popup", *popup)
            .with("focus_owner_pid", *owner),
        InputFault::ActionRunning { pid, focus_unread } => {
            let which = if *focus_unread { ", and the app with keyboard focus could not be read" } else { "" };
            Words::refused("app_running_element_action", format!("pid {pid} is still running the element action sent to it, most likely a dialog that opened inside that accessibility call{which}. No key was sent: a key event would freeze the app for good. Close the dialog with a pointer click on its Cancel or close button first.")).legacy()
        }
        InputFault::WmChord { keys, pid } => Words::refused("wm_chord_unavailable", format!("Refused {keys} on pid {pid}: the window manager acts on this chord, not the app."))
            .hint("Use the app's own command, or delivery_mode:\"foreground\" if the user allows it.")
            .with("verified", false)
            .with("chord", keys.as_str()),
        InputFault::CloseWindow { keys, pid, window, detail } => Words::new("close_window_failed", "none", format!("{keys} on pid {pid}: could not ask the window manager to close window {window}: {detail}"))
            .with("detail", detail.as_str()),
        InputFault::ForwardsKeys { tool, app } => {
            let (code, name, more) = match app {
                KeyForwarder::ScreenSharing => ("SCREEN_SHARING_REQUIRES_FOREGROUND_HID", "Screen Sharing", ""),
                KeyForwarder::IosSimulator => ("IOS_SIMULATOR_REQUIRES_FOREGROUND_HID", "The iOS Simulator", " In the background, use set_value on the field's element_token, or press_key."),
            };
            let reason = format!("{name} forwards physical keycodes, which background events do not carry");
            Words::refused(code, format!("{tool} requires delivery_mode:\"foreground\" and window_id here: {reason}.{more}"))
                .with("escalation", json!({"recommended": "foreground", "reason": reason, "requires": ["window_id"]}))
        }
        InputFault::PasteIntoBrowserField => Words::refused("paste_target_is_browser_chrome", "The browser's focused field is its own address or search bar, not a page field, so the paste was not sent. Focus the page field first (type_text with x,y, or a snapshot element_token), or use browser_cdp with Input.insertText for page text.").with("delivered", false),
        InputFault::ConsoleHost { class } => {
            let way = "Use a process or PTY execution channel for console setup, or launch a terminal host with a verifiable text-input route.";
            Words::refused("input_delivery_unavailable", format!("type_text is unavailable for native ConsoleHost window class '{class}': Windows can accept the text without delivering it to the prompt. {way}"))
                .with("target_class", class.as_str())
                .with("event_kind", event_name(Event::Text))
                .with("retryable", false)
                .with("alternative_route", "process_or_pty")
                .with("suggestion", way)
        }
        InputFault::Pointer { detail } => Words::new("background_pointer_failed", "none", format!("The background pointer failed before a press: {detail}."))
            .hint("Act on the element by its element_token, or retry with delivery_mode:\"foreground\" if the user allows it.")
            .with("reason", detail.as_str()),
        InputFault::ModifiedDrag { detail } => Words::refused("modified_pointer_unavailable", format!("Modified drags are unavailable on this compositor: {detail}. Drag without the modifier, or use the app's menu item or keyboard shortcut."))
            .with("verified", false)
            .with("detail", detail.as_str()),
        InputFault::TextBudget { chars, estimated_ms, budget_ms, per_char_ms, max_chunk, ax } => text_budget(*chars, *estimated_ms, *budget_ms, *per_char_ms, *max_chunk, *ax),
        InputFault::TextPartial { chars, delivered } => Words::new("type_text_incomplete", "partial", format!("type_text incomplete: delivered {delivered} of {chars} character(s); retry only the remaining suffix"))
            .with("requested_chars", *chars)
            .with("delivered_chars", *delivered)
            .with("retryable", true)
            .with("retry_from_character", *delivered),
        InputFault::TextSkipped { chars, skipped, effect } => {
            let count = skipped.chars().count();
            Words::new("type_text_incomplete", "unverifiable", format!("Typed {} of {chars} character(s); the current keyboard layout has no key for {count}: {skipped:?}. Read the field before typing more.", chars.saturating_sub(count)))
                .with("effect", json!(effect))
                .with("characters", *chars)
                .with("skipped", skipped.as_str())
                .with("verified", false)
        }
        InputFault::OptionNotFound { index, value, options, detail } => {
            let why = detail.clone().unwrap_or_else(|| format!("no option \"{value}\""));
            let list = if options.is_empty() { String::new() } else { format!(" Options: {options:?}.") };
            Words::new("option_not_found", "none", format!("set_value: element [{index}] has {why}; nothing was changed.{list} Use an option's exact title."))
                .with("options", if options.is_empty() { Value::Null } else { json!(options) })
                .with("detail", detail.clone())
        }
        InputFault::NotApplied { index, seen, route } => {
            let way = match route {
                WriteRoute::Win32Edit => "The control may limit its text length. Read the window before retrying.",
                WriteRoute::Accessibility => "Click the control, then type_text, or use a keyboard shortcut. If that needs the window in front, bring_to_front only if the user allows it.",
                WriteRoute::LibreOffice => "LibreOffice ignores accessibility writes but takes keys posted to its window: pass window_id, go to the cell with the Name Box (press_key cmd+shift+f5, then the address and return), then type_text the value and return.",
            };
            let now = seen.as_ref().map(|seen| format!("reads back \"{seen}\"")).unwrap_or_else(|| "still shows its old value".into());
            Words::new("write_not_applied", if seen.is_some() { "mismatch" } else { "not_applied" }, format!("set_value did not take: element [{index}] {now} after the write. {way}"))
                .with("verified", false)
        }
        InputFault::NoWriteRoute { index, detail } => Words::new("set_value_unavailable", "none", format!("set_value: element [{index}] takes no accessibility write and no keyboard fallback is available: {detail}. Click the field, then use type_text."))
            .with("detail", detail.as_str()),
        InputFault::FileName { pid, window, why } => file_name(*pid, *window, why),
        InputFault::Script { code, reason, saved } => match saved {
            Some(requested) => {
                let sent = if *requested { "The save request was sent" } else { "The save request may have reached the app" };
                Words::new("save_indeterminate", "indeterminate", format!("The save was tried through the app's scripting interface and did not confirm ({code}: {reason}). {sent} and its outcome is unknown: read the document's state before saving again."))
                    .with("status", "indeterminate")
                    .with("retryable", false)
                    .recommend("get_window_state", format!("{sent}; read the document's state before deciding whether to save again."))
            }
            None => Words::refused(code, reason.as_str()).legacy(),
        },
        InputFault::Interrupted { tool, detail, cell } => {
            let where_ = cell.as_ref().map(|cell| format!(" on {cell}")).unwrap_or_default();
            Words::new("delivery_failed", "unverifiable", format!("{tool}{where_} did not complete: {detail}. Read the window with get_window_state before retrying"))
                .with("cell", cell.clone())
        }
        InputFault::UserBusy { doing, waited, policy } => {
            let way = "Retry the same action; if the user is still busy, do other work first.";
            Words::refused(crate::user_activity::USER_BUSY_CODE, format!("Not done: the user was still using the mouse or keyboard after {:.1} s, and {doing} would flash a window over theirs, so nothing was sent. This is temporary. {way}", waited.as_secs_f64()))
                .with("retryable", true)
                .with("waited_ms", waited.as_millis() as u64)
                .with("idle_threshold_ms", policy.idle_threshold.as_millis() as u64)
                .with("pointer_threshold_ms", policy.pointer_threshold.as_millis() as u64)
                .with("suggestion", way)
        }
    }
}

/// Why core stopped a call, or the desktop did.
pub(crate) fn withheld(why: &Withheld) -> Words {
    match why {
        Withheld::ScreenLocked(message) => Words::refused(crate::screen_lock::SCREEN_LOCKED_CODE, message)
            .with("reason", message.as_str())
            .with("detail", message.as_str())
            .hint("The session screen is locked, so nothing was sent. Unlock the session and retry; do not retry with foreground delivery while locked."),
        Withheld::LockUnknown(message) => Words::new("foreground_unavailable", "none", message)
            .with("reason", message.as_str())
            .with("detail", message.as_str())
            .hint("The session's lock state could not be confirmed unlocked, so nothing was sent. Confirm the session is unlocked and retry."),
        Withheld::DesktopUnread { tool, session_missing } => {
            let hint = crate::element_token::SESSION_SCOPED_SNAPSHOTS;
            let (reason, text) = if *session_missing {
                ("session_missing", format!("{tool}: desktop-scope coordinates require a get_desktop_state screenshot in a session. Call get_desktop_state first and take x,y from the returned image. {hint}"))
            } else {
                ("desktop_never_read", format!("No get_desktop_state screenshot in this session: {tool} with scope:\"desktop\" takes coordinates from get_desktop_state (pass max_image_dimension:0 for full-size native pixels). Call get_desktop_state first with the same session and take x,y from that image. {hint}"))
            };
            Words {
                text,
                fields: json!({"code": "screenshot_context_missing", "reason": reason, "pid": null, "window_id": null, "hint": hint}),
            }
        }
        Withheld::DisplayAsleep(message) => Words {
            text: message.clone(),
            fields: json!({"code": "display_asleep", "status": "refused", "refusal": {"code": "display_asleep", "message": message}}),
        },
        Withheld::SecurityPrompt { owner } => {
            let text = format!("That window is a system security or consent prompt ({owner}), so nothing was sent. Answering it grants or refuses access on the user's behalf: leave it to the user.");
            let refusal = json!({"code": crate::security_prompt::SECURITY_PROMPT_PROTECTED, "message": text, "owner": owner});
            Words { text, fields: json!({"status": "refused", "refusal": refusal}) }
        }
        Withheld::UserPointer { event, at, pid, window, app, browser } => user_pointer(*event, *at, (*pid, *window, app), *browser),
        Withheld::DesktopInBackground(message) => Words::refused("background_unavailable", format!("{message}. To stay in the background, use target {{kind:\"window\", pid, window_id}} with x,y from that window's screenshot"))
            .foreground(*message),
        Withheld::WindowTarget { pid, window, owner } => {
            let (code, text) = match owner {
                Some(owner) => ("window_target_mismatch", format!("window_id {window} belongs to pid {owner}, not pid {pid}; call list_windows for a current pid and window_id.")),
                None => ("window_target_not_found", format!("window_id {window} is closed, stale, or invalid; call list_windows for a current pid and window_id.")),
            };
            Words::refused(code, text)
                .with("pid", *pid)
                .with("window_id", *window)
                .with("owner_pid", *owner)
        }
        Withheld::Overlay { facility, reason, message } => {
            let refusal = json!({"code": crate::agent_cursor::OVERLAY_FACILITY_UNAVAILABLE_CODE, "facility": facility, "reason": reason, "message": message});
            Words { text: message.clone(), fields: json!({"status": "refused", "refusal": refusal}) }
        }
        Withheld::MenuPath(message) => {
            let refusal = json!({"code": "menu_path_unavailable", "message": message});
            Words { text: message.clone(), fields: json!({"status": "refused", "refusal": refusal}) }
        }
        Withheld::Capture(error) => Words::refused("capture_publication_failed", format!("The screenshot could not be registered for capture_id actions: {error}")),
    }
}

fn user_pointer(
    event: Event,
    (x, y): (f64, f64),
    (pid, window, app): (u32, u64, &str),
    browser: bool,
) -> Words {
    const CODE: &str = "background_unavailable";
    let (tool, kind) = match event {
        Event::Move => ("hover", "pointer_move"),
        Event::Drag => ("drag", "drag"),
        Event::Scroll => ("scroll", "scroll"),
        _ => ("click", "click"),
    };
    let lead = format!("{tool} with a desktop target moves the user's real pointer, and ({x:.0}, {y:.0}) is over {app} (pid {pid}, window {window}), which is not the app in front, so this would do background work with the user's pointer. Nothing was sent.");
    let under = json!({"pid": pid, "window_id": window, "app_name": app});
    let words = if browser {
        let text = format!("{lead} {app} is a web browser: act on the page with the browser tools, which leave the user's pointer alone. Call get_browser_state with pid {pid} and window_id {window}, then browser_cdp (Input.dispatchMouseEvent or Input.insertText) with its target_id and tab_id. If get_browser_state refuses, make the browser_prepare call in its detail.next_call. If browser_prepare refuses too, this page cannot be driven in the background right now: say so rather than taking the user's pointer.");
        Words::refused(CODE, text)
            .recommend("page", "the point is on a background web browser page; the browser tools act on it without the user's pointer")
            .with("suggestion", "Use the browser tools: get_browser_state, then browser_cdp.")
            .with("next_call", json!({"tool": "get_browser_state", "arguments": {"pid": pid, "window_id": window}}))
    } else {
        let hover = if event == Event::Move {
            " (it moves only the agent cursor and hovers through a background route where one exists)"
        } else {
            ""
        };
        Words::refused(CODE, format!("{lead} Use a window target instead: target {{kind:\"window\", pid:{pid}, window_id:{window}}} with x,y in that window's screenshot pixels{hover}. Retry with delivery_mode:\"foreground\" only when nobody is using this screen or the user agreed to hand over the pointer."))
            .foreground("the desktop point is over a background app; a desktop-target pointer action would move the user's pointer")
    };
    words.with("event_kind", kind).with("window", under)
}

/// ` [window_point=(1, 2) screen_point=(3, 4)]`
pub(super) fn point_note(at: PixelPoint) -> String {
    let (x, y) = at.window;
    let screen = at
        .screen
        .map(|(x, y)| format!(" screen_point=({x}, {y})"))
        .unwrap_or_default();
    format!(" [window_point=({x}, {y}){screen}]")
}

pub(super) fn caution(caution: &Caution) -> String {
    match caution {
        Caution::Cleanup(detail) => format!("Warning: {detail}."),
        Caution::ActionStillRunning { pid } => format!("Warning: pid {pid} is still running this action, most likely with a dialog open. It answers no accessibility read until that closes: use a screenshot and pointer clicks for the dialog, and send no keys."),
        Caution::BriefForeground { frontmost_restored, pointer_restored } => {
            let front = if *frontmost_restored { "the user's app is in front again" } else { "the user's app could not be brought back to the front" };
            let pointer = match pointer_restored {
                Some(true) => "the pointer is back where it was",
                Some(false) => "the pointer could not be put back",
                None => "the pointer position could not be read",
            };
            format!("The operator allows a brief foreground step, and this action used one: the window came to the front and the real pointer moved for it. Now {front}, and {pointer}. Tell the user if either was not put back.")
        }
    }
}

fn foreground_step(caution: &Caution) -> Value {
    match caution {
        Caution::BriefForeground {
            frontmost_restored,
            pointer_restored,
        } => json!({
            "used": true,
            "reason": "drag_and_drop_session",
            "allowed_by": "CUA_DRIVER_ALLOW_BRIEF_FOREGROUND",
            "background_attempt": "no_drop",
            "restored_frontmost": frontmost_restored,
            "restored_pointer": pointer_restored,
        }),
        _ => Value::Null,
    }
}

impl From<Words> for ToolResult {
    fn from(words: Words) -> Self {
        let bare = words
            .fields
            .as_object()
            .is_none_or(|fields| fields.is_empty());
        let result = Self::error(words.text);
        if bare {
            result
        } else {
            result.with_structured(words.fields)
        }
    }
}

pub(crate) fn blocked(blocked: Blocked) -> ToolResult {
    let Blocked {
        fault,
        at,
        caution: beside,
        sent,
    } = blocked;
    let mut words = input_fault(&fault);
    if let Some(at) = at {
        words.text.push_str(&point_note(at));
        let pair = |(x, y): (i32, i32)| json!([x, y]);
        words = words
            .with("window_point", pair(at.window))
            .with("screen_point", at.screen.map(pair));
    }
    let note = beside.as_ref().map(|beside| {
        let said = caution(beside);
        if let Caution::Cleanup(detail) = beside {
            words.fields["warning"] = json!(detail);
        }
        let step = foreground_step(beside);
        if !step.is_null() {
            words.fields["foreground_step"] = step;
        }
        said
    });
    let mut result = ToolResult::from(words);
    result.content.extend(note.map(Content::text));
    result.action_record = match fault {
        InputFault::Lost { record, .. } => Some(*record),
        _ => sent.map(|sent| *sent),
    };
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_obstructed_element_names_the_obstruction_and_no_way_around_it() {
        let words = input_fault(&InputFault::Element {
            tool: "click",
            why: Unreachable::PointOwned {
                index: 4,
                at: (30, 40),
                owner: "panel \"banner\"".into(),
            },
        });
        assert_eq!(words.fields["code"], "element_bounds_unavailable");
        assert_eq!(words.fields["reason"], "point_owned_by_another_element");
        assert_eq!(words.fields["owner"], "panel \"banner\"");
        assert!(words.fields.get("hint").is_none());
        assert!(words.text.contains("banner") && words.text.contains("No click was sent"));
        assert!(!words.text.contains("click by pixel"));
    }

    #[test]
    fn a_shortcut_for_another_window_names_the_key_window() {
        let gate = |key_window| {
            input_fault(&InputFault::Gate {
                pid: 7,
                window: 91,
                refusal: BackgroundRefusal {
                    code: "window_not_key",
                    reason: "window 91 is not key".into(),
                    advice: None,
                },
                key_window,
            })
        };
        let named = gate(Some(102));
        assert_eq!(named.fields["key_window_id"], 102);
        assert!(named
            .text
            .contains("is not key. The app's key window is 102."));
        assert!(gate(None).fields.get("key_window_id").is_none());
    }
}
