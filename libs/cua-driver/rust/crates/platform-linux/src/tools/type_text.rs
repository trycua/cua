// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use async_trait::async_trait;
use cua_driver_contract::TypeTextInput;
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef},
    tool_args::parse_typed_projection,
};
use serde_json::{json, Value};
use std::{fs, sync::Arc};

use crate::type_text_readback::{
    type_text_key_events_verdict_result, type_text_structured, type_text_verdict_result,
    AxTypeContext, ReadbackVerdict,
};

use super::impl_::{
    announce_keyboard_target, atspi_text_outcome_unknown, atspi_up, atspi_write,
    attach_focus_guard, background_keyboard_refusal, background_virtual_text,
    coordinate_frame_is_desktop, coordinate_frame_schema, focus_by_pixel,
    focus_hyprland_foreground, focus_nested_inject_target, foreground_hyprland_refusal,
    foreground_structured, hyprland_foreground, hyprland_input_result, inject_terminal_input,
    input_error_result, invalid_pointer_arguments, is_chromium_embedder, is_popup_keyboard_grab,
    is_terminal_process, is_webkitgtk_embedder, isolated_hyprland_background,
    isolated_hyprland_refusal, isolated_hyprland_result, isolated_hyprland_task_error,
    keys_refused_for_focused_app_while_action_runs, keys_refused_while_action_runs,
    named_session_cursor_key, position_named_session_keyboard_cursor, prove_token_element,
    refuse_if_disabled, resolve_cursor_key, spawn_blocking_bounded, spawn_isolated_hyprland,
    stale_observed_element, text_typing_budget, unavailable_chromium_background,
    unavailable_wayland_focused_input_background, unavailable_webkit_keyboard_background,
    with_cleanup_warning, KeyRoute, ToolState,
};

/// What the Qt5 synthetic-focus workaround did: the AT-SPI write's own
/// outcome, and the error of the FocusOut sent after it, if any.
struct SyntheticFocusWrite<T = ()> {
    write: anyhow::Result<T>,
    focus_out: Option<anyhow::Error>,
}

/// Send FocusIn (Qt5 exposes its widget tree only to a focused window),
/// write, then FocusOut. A failed FocusOut is kept beside the write's
/// outcome instead of replacing it: the write may already have landed.
fn write_with_synthetic_focus<T>(
    focus_in: impl FnOnce() -> anyhow::Result<()>,
    write: impl FnOnce() -> anyhow::Result<T>,
    focus_out: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<SyntheticFocusWrite<T>> {
    focus_in()?;
    std::thread::sleep(std::time::Duration::from_millis(100));
    let write = write();
    let focus_out = focus_out().err();
    Ok(SyntheticFocusWrite { write, focus_out })
}

/// The result of a synthetic-focus write, or `None` when nothing was written
/// and the caller may try its next route. A write that landed or may have
/// landed ends the call; a failed FocusOut is a warning on that result.
fn synthetic_focus_write_result<T>(
    written: SyntheticFocusWrite<T>,
    delivery: crate::input::delivery::DeliveryMode,
    delivered: impl FnOnce(T) -> ToolResult,
) -> Option<ToolResult> {
    let result = match written.write {
        Ok(value) => delivered(value),
        Err(ref error) if crate::atspi::input_may_have_landed(error) => {
            atspi_text_outcome_unknown(delivery, error)
        }
        Err(_) => return None,
    };
    let warning = written.focus_out.map(|error| {
        format!("the synthetic FocusOut sent after the write failed ({error:#}), so the window may still act as focused")
    });
    Some(with_cleanup_warning(result, warning))
}

#[cfg(test)]
#[test]
fn a_failed_focus_out_never_hides_a_write_that_was_sent() {
    use crate::input::delivery::DeliveryMode;
    let failing_focus_out = || Err(anyhow::anyhow!("X11 connection lost"));
    let attempt = |write: anyhow::Result<()>| {
        let written = write_with_synthetic_focus(|| Ok(()), || write, failing_focus_out)
            .expect("the FocusOut error is kept beside the write, not returned");
        assert!(written.focus_out.is_some());
        synthetic_focus_write_result(written, DeliveryMode::BackgroundPreferred, |()| {
            ToolResult::text("Typed 5 character(s) (via AT-SPI with focus workaround).")
                .with_structured(type_text_structured("ax", 5, false))
        })
    };
    let warned = |wire: &Value| {
        let text = wire["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("Warning: the synthetic FocusOut"), "{text}");
        assert!(wire["structuredContent"]["warning"]
            .as_str()
            .is_some_and(|warning| warning.contains("X11 connection lost")));
    };

    // Delivered: still a success, so the caller never writes again.
    let delivered = attempt(Ok(())).expect("a delivered write ends the call");
    assert_ne!(delivered.is_error, Some(true));
    let wire = serde_json::to_value(&delivered).unwrap();
    assert_eq!(wire["structuredContent"]["path"], "ax");
    warned(&wire);

    // Sent and failed: still the unknown outcome, never a plain X11 error.
    let sent = anyhow::Error::new(crate::atspi::InputMayHaveLanded(
        "EditableText.InsertText did not answer in time".into(),
    ));
    let unknown = attempt(Err(sent)).expect("input that may have landed ends the call");
    assert_eq!(unknown.is_error, Some(true));
    let wire = serde_json::to_value(&unknown).unwrap();
    assert_eq!(wire["structuredContent"]["effect"], "unverifiable");
    assert_eq!(
        wire["structuredContent"]["delivery"],
        json!({"mode": "unknown"})
    );
    assert!(wire["structuredContent"].get("escalation").is_none());
    warned(&wire);

    // Nothing written: the next route may run.
    assert!(attempt(Err(anyhow::anyhow!("no editable exposed"))).is_none());
}

/// `wayland::type_text_focused`, one call per character when `pacing` is
/// positive. Wayland backends send a whole string in one request, so the
/// default needs no batching here.
fn wayland_focused_paced(text: &str, pacing: crate::input::TypePacing) -> anyhow::Result<()> {
    if pacing.is_batched() {
        return crate::wayland::type_text_focused(text);
    }
    crate::wayland::type_text_focused_paced(text, std::time::Duration::from_millis(pacing.delay_ms))
}

/// Extra call time a paced `type_text` needs on top of [`text_typing_budget`].
fn paced_extra(chars: usize, pacing: crate::input::TypePacing) -> std::time::Duration {
    std::time::Duration::from_millis(pacing.delay_ms.saturating_mul(chars as u64))
}

fn bounded_step(cap: std::time::Duration) -> std::time::Duration {
    crate::interaction::operation_deadline(cap).saturating_duration_since(std::time::Instant::now())
}

struct KwinReadbackHost<'a> {
    window_id: u64,
    object_ref: &'a crate::atspi::native::ObjectRef,
    deadline: std::time::Instant,
}

impl crate::kwin_input_ready::ReadbackHost for KwinReadbackHost<'_> {
    fn remaining(&mut self) -> std::time::Duration {
        self.deadline
            .saturating_duration_since(std::time::Instant::now())
    }

    fn read(&mut self, timeout: std::time::Duration) -> crate::type_text_readback::ReadbackValue {
        crate::atspi::read_readback_ref(self.object_ref, timeout)
    }

    fn still_focused(&mut self, timeout: std::time::Duration) -> bool {
        crate::wayland::kwin_gate::holds_focus_for(self.window_id, timeout)
    }

    fn sleep(&mut self, duration: std::time::Duration) {
        std::thread::sleep(duration);
    }
}

/// Wait for a KWin foreground keystroke sequence to be observed by the input
/// gate and (when a writable editable was snapshotted before typing) reflected
/// in AT-SPI while `window_id` still holds focus, before the prior window is
/// restored.
fn verify_kwin_typed(
    window_id: u64,
    text: &str,
    target: Option<&crate::atspi::WrittenEditable>,
    frame: Option<&crate::atspi::native::ObjectRef>,
) -> anyhow::Result<ReadbackVerdict> {
    use crate::kwin_input_ready::{
        format_focus_lost_after_send, poll_readback_guarded, GateDrain, KEY_READBACK_BUDGET,
        POST_SEND_SYNC_TIMEOUT,
    };
    match crate::wayland::kwin_gate::drain_expected_input(window_id) {
        GateDrain::Ready => {}
        GateDrain::Dropped | GateDrain::Incomplete => {
            // `kwin_gate::gated` disarms right after this body returns and
            // reports `input_interrupted` or `input_unverified` from the gate.
            return Ok(ReadbackVerdict::Unverifiable);
        }
    }
    if let Some(written) = target {
        let mut host = KwinReadbackHost {
            window_id,
            object_ref: &written.object_ref,
            deadline: crate::interaction::operation_deadline(KEY_READBACK_BUDGET),
        };
        let guarded = poll_readback_guarded(text, &written.before, &mut host);
        if guarded.focus_lost && !matches!(guarded.verdict, ReadbackVerdict::Confirmed { .. }) {
            anyhow::bail!(
                "{}",
                format_focus_lost_after_send(window_id, text.chars().count())
            );
        }
        return Ok(guarded.verdict);
    }
    // No readable editable was snapshotted (for example an empty window,
    // password field, or terminal). When the window is registered on AT-SPI,
    // perform one bounded state query so the client's main loop completes a
    // round-trip before focus is restored, without a blind sleep.
    if let Some(frame) = frame {
        crate::atspi::sync_kwin_frame(frame, bounded_step(POST_SEND_SYNC_TIMEOUT));
    }
    Ok(ReadbackVerdict::Unverifiable)
}

/// Poll the written AT-SPI accessible briefly (so async toolkits such as
/// Firefox/Gecko e10s can post their updated text cache) and build an honest
/// `ToolResult` from the read-back verdict. Chromium embedders skip trusting
/// positive read-back because their bridge can echo writes the renderer never
/// observed.
async fn type_text_ax_result_verified(
    pid: u32,
    element_index: Option<usize>,
    written: crate::atspi::WrittenEditable,
    text: &str,
    route: &str,
    foreground: bool,
) -> ToolResult {
    let text_len = text.chars().count();
    let chromium_embedder = is_chromium_embedder(pid);
    let verdict = if chromium_embedder {
        ReadbackVerdict::Unverifiable
    } else {
        let text_owned = text.to_owned();
        tokio::task::spawn_blocking(move || crate::atspi::verify_typed(&written, &text_owned))
            .await
            .unwrap_or(ReadbackVerdict::Unverifiable)
    };
    type_text_verdict_result(
        AxTypeContext {
            chromium_embedder,
            element_index,
            text_len,
            route,
            foreground,
        },
        verdict,
    )
}

/// Qt5 maps its own GUI library; only then is the synthetic-FocusIn bridge
/// workaround in `type_text` worth two extra AT-SPI walks.
fn is_qt5_process(pid: u32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/maps"))
        .map(|maps| maps.contains("libQt5Gui") || maps.contains("libQt5Widgets"))
        .unwrap_or(false)
}

#[cfg(test)]
#[test]
fn type_text_routes_isolated_background_before_generic_wayland_refusal() {
    let source = include_str!("type_text.rs");
    let invoke = source
        .rsplit_once("impl Tool for TypeTextTool {")
        .unwrap()
        .1
        .split_once("async fn invoke")
        .unwrap()
        .1;
    let isolated = invoke
        .find("isolated_hyprland_background(delivery)")
        .expect("type_text must select isolated Hyprland background delivery");
    let generic = invoke
        .find("unavailable_wayland_focused_input_background")
        .expect("type_text must retain the generic Wayland refusal");
    assert!(
        isolated < generic,
        "the plugin route must run before the generic focused-input refusal"
    );
    assert!(invoke.contains("execute_background_text"));
}

#[cfg(test)]
#[test]
fn type_text_wayland_foreground_uses_target_foreground_after_background_refusal() {
    use crate::desktop::{Compositor, Desktop};
    use crate::interaction::{foreground_policy, RestoreMode};

    assert_eq!(
        foreground_policy(Desktop::Wayland(Compositor::Other)).typing,
        RestoreMode::RestorePrevious
    );
    let source = include_str!("type_text.rs");
    let invoke = source
        .rsplit_once("impl Tool for TypeTextTool {")
        .unwrap()
        .1
        .split_once("async fn invoke")
        .unwrap()
        .1;
    let wayland_branch = invoke
        .find("if crate::wayland::is_wayland() {")
        .expect("type_text must keep its native Wayland branch");
    let tail = &invoke[wayland_branch..];
    let bg_refusal = tail
        .find("if !delivery.is_foreground()")
        .expect("type_text must refuse background delivery on native Wayland");
    let fg_guard = tail
        .find("crate::interaction::with_target_foreground")
        .expect("type_text must activate and verify via with_target_foreground");
    let focused_send = tail
        .find("wayland_focused_paced")
        .expect("type_text must inject text only inside the verified foreground transaction");
    assert!(bg_refusal < fg_guard && fg_guard < focused_send);
    assert!(tail.contains("crate::interaction::session_policy().typing"));
}

// ── type_text ─────────────────────────────────────────────────────────────────

pub struct TypeTextTool {
    pub(crate) state: Arc<ToolState>,
}
static TYPE_DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

impl TypeTextTool {
    pub(super) fn validate_args(&self, args: &Value) -> Result<(), ToolResult> {
        use cua_driver_core::tool_args::ArgsExt as _;
        if (args.opt_str("scope").as_deref() == Some("desktop")
            || coordinate_frame_is_desktop(args))
            && args.get("pid").is_none()
        {
            parse_typed_projection::<TypeTextInput>("type_text", args)?;
            return Ok(());
        }
        let pid = args.u64_or("pid", 0) as u32;
        args.require_str("text")?;
        self.state.snapshots.resolve(pid as i32, args)?;
        Ok(())
    }
}

#[async_trait]
impl Tool for TypeTextTool {
    fn def(&self) -> &ToolDef {
        TYPE_DEF.get_or_init(|| ToolDef {
            name: "type_text".into(),
            description: "Type via AT-SPI or key events. Foreground input can change focus.".into(),
            input_schema: json!({
                "type":"object","required":["text"],"properties":{
                    "session": cua_driver_core::tool_schema::session_schema(),
                    "pid":{"type":"integer","description":"Target process ID. Omit with scope \"desktop\" to type into the focused application."},
                    "window_id":{"type":"integer","description":"Window id from list_windows. Required with x/y; optional with element_token (the token carries it)."},
                    "text":{"type":"string","description":"Text to type."},
                    "delay_ms":{"type":"integer","minimum":0,"maximum":200,"description":"Milliseconds between characters. Default 0 sends batched key events (up to 16 per batch; Return and Tab stay real key presses). A positive value sends one key per character with this pause, for debounced search boxes and autocomplete."},
                    "literal":{"type":"boolean","description":"Type text exactly as given; by default a trailing run of unbalanced agent-protocol closing tags is dropped."},
                    "element_token": cua_driver_core::tool_schema::element_token_schema(),
                    "x":{"type":"number","description":"With y and no token, click before typing to focus a rendered field. Use window screenshot pixels. For get_desktop_state pixels set scope:\"desktop\" or coordinate_frame:\"desktop\" to avoid clicking the wrong field."},
                    "y":{"type":"number","description":"Pixel Y of the field (see x)."},
                    "scope":{"type":"string","enum":["window","desktop"],"default":"window","description":"Use \"desktop\" with no pid to type into the focused application. Default \"window\"."},
                    "coordinate_frame": coordinate_frame_schema(),
                    "delivery_mode": crate::input::delivery::delivery_mode_schema()
                },"additionalProperties":false
            }),
            read_only: false, destructive: true, idempotent: false, open_world: true,
        })
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        use cua_driver_core::tool_args::ArgsExt;
        let pacing = crate::input::TypePacing::from_args(&args);
        if (args.opt_str("scope").as_deref() == Some("desktop")
            || coordinate_frame_is_desktop(&args))
            && args.get("pid").is_none()
        {
            let input = match parse_typed_projection::<TypeTextInput>("type_text", &args) {
                Ok(input) => input,
                Err(result) => return result,
            };
            let text = cua_driver_core::text_sanitize::strip_unless_literal(&input.text, &args)
                .into_owned();
            if let Some(refusal) = keys_refused_for_focused_app_while_action_runs().await {
                return refusal;
            }
            position_named_session_keyboard_cursor(&self.state, &args, 0, 0, None, None, false)
                .await;
            let wayland = crate::wayland::is_wayland();
            let path = if wayland { "wayland_focused" } else { "xtest" };
            let result = spawn_blocking_bounded(
                "desktop type_text",
                text_typing_budget(&text) + paced_extra(text.chars().count(), pacing),
                move || {
                    if wayland {
                        wayland_focused_paced(&text, pacing)
                    } else {
                        crate::input::send_type_text_xtest_paced(&text, pacing)
                    }
                },
            )
            .await;
            return match result {
                Ok(Ok(())) => ToolResult::text("Typed text into the focused desktop application.")
                    .with_structured(
                        json!({"scope":"desktop","path":path,"effect":"unverifiable"}),
                    ),
                Ok(Err(error)) => input_error_result(error),
                Err(error) => ToolResult::error(format!("Task error: {error}")),
            };
        }
        let mut pid = args.u64_or("pid", 0) as u32;
        let text_raw = match args.require_str("text") {
            Ok(v) => v,
            Err(e) => return e,
        };
        // Strip trailing agent-protocol closing tags — see
        // cua_driver_core::text_sanitize docs for rationale.
        let text =
            cua_driver_core::text_sanitize::strip_unless_literal(&text_raw, &args).into_owned();
        let resolved = match self.state.snapshots.resolve(pid as i32, &args) {
            Ok(r) => r,
            Err(e) => return e,
        };
        let (resolved_elem_idx, resolved_window_id) = match &resolved {
            cua_driver_core::element_token::ResolvedElement::Element {
                element_index,
                window_id,
                ..
            } => (Some(*element_index), Some(*window_id)),
            cua_driver_core::element_token::ResolvedElement::None => (None, None),
        };
        let xid_opt = resolved_window_id.or(args.opt_u64("window_id"));

        // Resolve XID: use window_id if given, else first window for pid.
        let xid = match xid_opt {
            Some(x) => x,
            None => {
                let windows = tokio::task::spawn_blocking(move || {
                    crate::x11::list_windows(if pid == 0 { None } else { Some(pid) })
                })
                .await
                .unwrap_or_default();
                // pid omitted: the keys go to the active window, like a
                // physical keyboard would, and the action adopts its pid.
                let chosen = if pid == 0 {
                    let active = crate::x11::active_window();
                    windows
                        .iter()
                        .find(|w| Some(w.xid) == active && w.pid.is_some())
                        .or_else(|| windows.iter().find(|w| w.is_on_screen && w.pid.is_some()))
                } else {
                    // The pid's active window, else its largest on-screen
                    // toplevel: LibreOffice and GIMP own hidden/utility
                    // toplevels that a plain `first()` could pick, and an
                    // unmapped window cannot take the virtual keyboard focus.
                    let active = crate::x11::active_window();
                    windows
                        .iter()
                        .find(|w| Some(w.xid) == active)
                        .or_else(|| {
                            windows
                                .iter()
                                .filter(|w| w.is_on_screen)
                                .max_by_key(|w| u64::from(w.width) * u64::from(w.height))
                        })
                        .or_else(|| windows.first())
                };
                match chosen {
                    Some(w) => {
                        if pid == 0 {
                            pid = w.pid.unwrap_or(0);
                        }
                        w.xid
                    }
                    None => {
                        return ToolResult::error(format!(
                            "No windows found for pid {pid}. Provide window_id."
                        ))
                    }
                }
            }
        };
        if let Some(refusal) = keys_refused_while_action_runs(pid, xid).await {
            return refusal;
        }
        let token = match prove_token_element(pid, &resolved, "type_text").await {
            Ok(token) => token,
            Err(refusal) => return refusal,
        };
        if let Some(refusal) = refuse_if_disabled(pid, &resolved, "type_text").await {
            return refusal;
        }
        let delivery = crate::input::delivery::DeliveryMode::from_args(&args);
        if isolated_hyprland_background(delivery)
            && resolved_elem_idx.is_none()
            && args.get("x").is_none()
            && args.get("y").is_none()
        {
            if xid_opt.is_none() {
                return isolated_hyprland_refusal(
                    "an exact window_id is required for isolated text",
                );
            }
            match crate::wayland::hyprland_input::text_actions(&text) {
                Ok(actions) if !actions.is_empty() => {}
                Ok(_) => return isolated_hyprland_refusal("background text must not be empty"),
                Err(error) => return isolated_hyprland_refusal(error.to_string()),
            }
            position_named_session_keyboard_cursor(&self.state, &args, pid, xid, None, None, true)
                .await;
            let owner = named_session_cursor_key(&args);
            let (_cancellation, dispatch) =
                match spawn_isolated_hyprland(&args, move |cancellation| {
                    crate::wayland::hyprland_input::execute_background_text(
                        owner,
                        pid,
                        xid,
                        &text,
                        cancellation,
                    )
                }) {
                    Ok(dispatch) => dispatch,
                    Err(refusal) => return refusal,
                };
            return match dispatch.await {
                Ok(result) => isolated_hyprland_result(result),
                Err(error) => isolated_hyprland_task_error(error, false),
            };
        }
        if let Some(refusal) = unavailable_chromium_background(pid, delivery) {
            return refusal;
        }
        if resolved_elem_idx.is_none() {
            if let Some(refusal) = unavailable_wayland_focused_input_background(delivery, true) {
                return refusal;
            }
        }

        let px = args.get("x").and_then(|value| value.as_f64());
        let py = args.get("y").and_then(|value| value.as_f64());
        if px.is_some() != py.is_some() {
            return invalid_pointer_arguments(
                "type_text",
                "x and y must be passed together (a pixel focus point), or neither",
            );
        }
        if px.is_some() && resolved_elem_idx.is_some() {
            return ToolResult::error(
                "Pass either element_token (ax) or x,y (px) to type_text, not both.",
            );
        }

        if hyprland_foreground(delivery) {
            if xid_opt.is_none() {
                return foreground_hyprland_refusal("an exact window_id is required");
            }
            // Native editables retain their verifiable, addressed AT-SPI route.
            if !is_chromium_embedder(pid) && !is_webkitgtk_embedder(pid) {
                if let Some(element) = token.clone() {
                    let idx = element.index;
                    let text_ax = text.clone();
                    let written = tokio::task::spawn_blocking(move || {
                        crate::atspi::type_into_token_target(pid, &element, &text_ax)
                    })
                    .await;
                    // Sent and failed: typing keys on top would type twice.
                    if let Ok(Err(error)) = &written {
                        if crate::atspi::input_may_have_landed(error) {
                            return atspi_text_outcome_unknown(delivery, error);
                        }
                    }
                    if let Ok(Ok(written)) = written {
                        position_named_session_keyboard_cursor(
                            &self.state,
                            &args,
                            pid,
                            xid,
                            token.clone(),
                            None,
                            true,
                        )
                        .await;
                        return type_text_ax_result_verified(
                            pid,
                            Some(idx),
                            written,
                            &text,
                            "via targeted AT-SPI",
                            delivery.is_foreground(),
                        )
                        .await;
                    }
                }
            }
            match crate::wayland::hyprland_input::text_actions(&text) {
                Ok(actions) if !actions.is_empty() => {}
                Ok(_) => return foreground_hyprland_refusal("foreground text must not be empty"),
                Err(error) => return foreground_hyprland_refusal(error.to_string()),
            }
            if let Err(error) =
                focus_hyprland_foreground(&self.state, &args, pid, xid, token.clone(), px.zip(py))
                    .await
            {
                return error;
            }
            if named_session_cursor_key(&args).is_some() {
                if px.is_none() {
                    position_named_session_keyboard_cursor(
                        &self.state,
                        &args,
                        pid,
                        xid,
                        token.clone(),
                        None,
                        true,
                    )
                    .await;
                }
            } else {
                announce_keyboard_target(&args, pid, xid, token.clone(), px.zip(py)).await;
            }
            let owner = named_session_cursor_key(&args);
            let (_cancellation, dispatch) =
                match spawn_isolated_hyprland(&args, move |cancellation| {
                    crate::wayland::hyprland_input::execute_foreground_text(
                        owner,
                        pid,
                        xid,
                        &text,
                        cancellation,
                    )
                }) {
                    Ok(dispatch) => dispatch,
                    Err(_) => {
                        return foreground_hyprland_refusal(
                            "authenticated admitted lifecycle required",
                        )
                    }
                };
            return hyprland_input_result(
                match dispatch.await {
                    Ok(result) => result,
                    Err(error) => Err(crate::wayland::hyprland_input::unknown_dispatch(
                        error.into(),
                        0,
                    )),
                },
                true,
            );
        }

        position_named_session_keyboard_cursor(
            &self.state,
            &args,
            pid,
            xid,
            token.clone(),
            px.zip(py),
            true,
        )
        .await;

        let text_len = text.chars().count();
        // Native toolkit editables have a stronger focus-free route than raw
        // compositor keyboard injection. Keep Chromium/WebKit on real key events
        // because their accessibility bridges may echo a write that never reaches
        // renderer-owned state.
        if let Some(element) = token.clone().filter(|_| {
            crate::wayland::is_inject_mode()
                && !is_chromium_embedder(pid)
                && !is_webkitgtk_embedder(pid)
        }) {
            let text_at = text.clone();
            let target = element.clone();
            let targeted = tokio::task::spawn_blocking(move || {
                crate::atspi::type_into_token_target(pid, &target, &text_at)
            })
            .await;
            // Sent and failed: injected keys on top would type twice.
            if let Ok(Err(error)) = &targeted {
                if crate::atspi::input_may_have_landed(error) {
                    return atspi_text_outcome_unknown(delivery, error);
                }
            }
            if let Ok(Ok(written)) = targeted {
                return type_text_ax_result_verified(
                    pid,
                    Some(element.index),
                    written,
                    &text,
                    "via targeted AT-SPI",
                    delivery.is_foreground(),
                )
                .await;
            }
        }
        // The private nested compositor can target the owning Wayland client
        // directly. Establish widget-local focus first, without changing the
        // compositor's focused toplevel, so keys reach the addressed control.
        if crate::wayland::is_inject_mode() {
            if let Err(error) =
                focus_nested_inject_target(&self.state, &args, pid, xid, token.clone(), px.zip(py))
                    .await
            {
                return error;
            }
            let text_w = text.clone();
            let result = tokio::task::spawn_blocking(move || {
                crate::wayland::inject_type_text(pid, xid, &text_w)
            })
            .await;
            return match result {
                Ok(Ok(())) => ToolResult::text(format!(
                    "Typed {text_len} character(s) (focus-free via cua-compositor)."
                ))
                .with_structured(type_text_structured(
                    "key_events",
                    text_len,
                    false,
                )),
                Ok(Err(e)) => ToolResult::error(e.to_string()),
                Err(e) => ToolResult::error(format!("Task error: {e}")),
            };
        }

        // ── px form: focus by pixel-click, then type into the now-focused element ──
        // Pass x,y (no element_token) for an *element px action*: pixel-click
        // the field to give the renderer the real keyboard focus the AT-SPI path
        // can't, then fall through to the focused-element type path below (it
        // escalates AT-SPI → key events and lands once focused). Reuses ClickTool's
        // exact coordinate translation + delivery_mode.
        if let (Some(cx), Some(cy)) = (px, py) {
            if let Some(refusal) = unavailable_webkit_keyboard_background(pid, delivery) {
                return refusal;
            }
            let from_zoom = args.bool_or("from_zoom", false);
            if let Err(e) = focus_by_pixel(
                &self.state,
                pid,
                Some(xid),
                (cx, cy),
                delivery.is_foreground(),
                &args,
                from_zoom,
            )
            .await
            {
                return e;
            }
            // resolved_elem_idx stays None → the type path below writes to the now-
            // focused element via the background key / AT-SPI rung.
        }

        if resolved_elem_idx.is_some() {
            if let Some(refusal) = unavailable_webkit_keyboard_background(pid, delivery) {
                return refusal;
            }
        }

        // Renderer EditableText writes can update the accessible value without
        // emitting the DOM input event. For an explicit foreground request on
        // native Wayland, focus the named field and send real keyboard input so
        // Chromium/WebKit observe the same event sequence as a user.
        if delivery.is_foreground()
            && crate::wayland::is_wayland()
            && (is_chromium_embedder(pid) || is_webkitgtk_embedder(pid))
        {
            if let Some(element) = token.clone() {
                let idx = element.index;
                let text_w = text.clone();
                let result = spawn_blocking_bounded(
                    "type_text",
                    text_typing_budget(&text_w) + paced_extra(text_w.chars().count(), pacing),
                    move || {
                        let kwin_target = crate::wayland::is_kwin_window(xid);
                        let kwin_frame = kwin_target
                            .then(|| {
                                crate::atspi::kwin_window_frame(
                                    pid,
                                    xid,
                                    bounded_step(crate::kwin_input_ready::FRAME_RESOLVE_BUDGET),
                                )
                            })
                            .flatten();
                        crate::interaction::with_target_foreground(
                            pid,
                            xid,
                            crate::interaction::session_policy().typing,
                            || {
                                if !crate::atspi::focus_token(pid, &element)? {
                                    anyhow::bail!(
                                        "AT-SPI Component.GrabFocus returned false for element {idx}"
                                    );
                                }
                                if kwin_target {
                                    crate::wayland::kwin_gate::confirm_keyboard_ready(
                                        xid,
                                        kwin_frame.as_ref(),
                                    )?;
                                    crate::wayland::kwin_gate::ensure_still_focused(xid)?;
                                }
                                let ((), route) = crate::wayland::keyboard_route::tracked(|| {
                                    wayland_focused_paced(&text_w, pacing)
                                })?;
                                if kwin_target && !text_w.is_empty() {
                                    let verdict =
                                        verify_kwin_typed(xid, &text_w, None, kwin_frame.as_ref())?;
                                    return Ok((route, Some(verdict)));
                                }
                                Ok((route, None))
                            },
                        )
                    },
                )
                .await;
                return match result {
                    Ok(Ok((route, Some(verdict)))) => type_text_key_events_verdict_result(
                        text_len,
                        &crate::wayland::keyboard_route::via(route),
                        verdict,
                    ),
                    Ok(Ok((route, None))) => ToolResult::text(format!(
                        "Typed {text_len} character(s){}.",
                        crate::wayland::keyboard_route::via(route)
                    ))
                    .with_structured(type_text_structured("key_events", text_len, false)),
                    Ok(Err(error)) => stale_observed_element("type_text", idx, &error)
                        .unwrap_or_else(|| input_error_result(error)),
                    Err(error) => ToolResult::error(format!("Task error: {error}")),
                };
            }
        }

        // AX addressing names one exact editable. Try this focus-free route
        // before native Wayland keyboard injection, which can only target the
        // compositor's globally focused surface.
        if let Some(element) = token.clone() {
            let text_at = text.clone();
            let target = element.clone();
            let (targeted, guard) = match atspi_write(
                "type_text",
                text_typing_budget(&text),
                delivery,
                pid,
                xid,
                move || crate::atspi::type_into_token_target(pid, &target, &text_at),
            )
            .await
            {
                Ok(result) => result,
                Err(error) => return error,
            };
            if let Err(error) = &targeted {
                // The observed object is gone: nothing was written to it.
                if let Some(stale) = stale_observed_element("type_text", element.index, error) {
                    return stale;
                }
            }
            match targeted {
                Ok(written) => {
                    let result = type_text_ax_result_verified(
                        pid,
                        Some(element.index),
                        written,
                        &text,
                        "via targeted AT-SPI",
                        delivery.is_foreground(),
                    )
                    .await;
                    return attach_focus_guard(result, guard.as_ref());
                }
                // Sent and failed: the text may be in the field. Report that
                // instead of a refusal whose foreground retry, or a later key
                // route, would type it twice.
                Err(error) if crate::atspi::input_may_have_landed(&error) => {
                    return atspi_text_outcome_unknown(delivery, &error);
                }
                Err(_) if !delivery.is_foreground() && crate::wayland::is_wayland() => {
                    return crate::input::delivery::background_unavailable_error(
                        crate::input::delivery::BackgroundUnavailable::FocusedInputOnly,
                    );
                }
                _ => {}
            }
        }

        // Native Wayland: keys go to the *focused* surface (no pid/window
        // targeting in the protocol). Type via the virtual-keyboard tool; pair
        // with a prior `click`/`activate` to focus the intended window.
        if crate::wayland::is_wayland() {
            if !delivery.is_foreground() {
                return crate::input::delivery::background_unavailable_error(
                    crate::input::delivery::BackgroundUnavailable::FocusedInputOnly,
                );
            }
            let text_w = text.clone();
            let element = token.clone();
            let chromium_or_webkit = is_chromium_embedder(pid) || is_webkitgtk_embedder(pid);
            let result = spawn_blocking_bounded(
                "type_text",
                text_typing_budget(&text_w) + paced_extra(text_w.chars().count(), pacing),
                move || {
                    let kwin_target = crate::wayland::is_kwin_window(xid);
                    // Resolve the unique AT-SPI frame before activation so the
                    // shared focus tracker is subscribed before KWin sends the
                    // focus-enter event.
                    let kwin_frame = kwin_target
                        .then(|| {
                            crate::atspi::kwin_window_frame(
                                pid,
                                xid,
                                bounded_step(crate::kwin_input_ready::FRAME_RESOLVE_BUDGET),
                            )
                        })
                        .flatten();
                    crate::interaction::with_target_foreground(
                        pid,
                        xid,
                        crate::interaction::session_policy().typing,
                        || {
                            if let Some(element) = &element {
                                if !crate::atspi::focus_token(pid, element)? {
                                    anyhow::bail!(
                                        "AT-SPI Component.GrabFocus returned false for element {}",
                                        element.index
                                    );
                                }
                            }
                            if kwin_target {
                                crate::wayland::kwin_gate::confirm_keyboard_ready(
                                    xid,
                                    kwin_frame.as_ref(),
                                )?;
                            }
                            let readback_target = if kwin_target
                                && !chromium_or_webkit
                                && crate::kwin_input_ready::supports_key_readback(&text_w)
                            {
                                let budget =
                                    bounded_step(crate::kwin_input_ready::FOCUS_SNAPSHOT_BUDGET);
                                match &element {
                                    Some(element) => crate::atspi::snapshot_token_editable(
                                        element, &text_w, budget,
                                    ),
                                    None => kwin_frame.as_ref().and_then(|frame| {
                                        crate::atspi::snapshot_focused_editable_in_frame(
                                            frame, &text_w, budget,
                                        )
                                    }),
                                }
                            } else {
                                None
                            };
                            if kwin_target {
                                crate::wayland::kwin_gate::ensure_still_focused(xid)?;
                            }
                            let ((), route) = crate::wayland::keyboard_route::tracked(|| {
                                wayland_focused_paced(&text_w, pacing)
                            })?;
                            if kwin_target && !text_w.is_empty() {
                                let verdict = verify_kwin_typed(
                                    xid,
                                    &text_w,
                                    readback_target.as_ref(),
                                    kwin_frame.as_ref(),
                                )?;
                                return Ok((route, Some(verdict)));
                            }
                            Ok((route, None))
                        },
                    )
                },
            )
            .await;
            return match result {
                Ok(Ok((route, Some(verdict)))) => type_text_key_events_verdict_result(
                    text_len,
                    &crate::wayland::keyboard_route::via(route),
                    verdict,
                ),
                Ok(Ok((route, None))) => ToolResult::text(format!(
                    "Typed {text_len} character(s){}.",
                    crate::wayland::keyboard_route::via(route)
                ))
                .with_structured(type_text_structured(
                    "key_events",
                    text_len,
                    false,
                )),
                Ok(Err(e)) => resolved_elem_idx
                    .and_then(|idx| stale_observed_element("type_text", idx, &e))
                    .unwrap_or_else(|| input_error_result(e)),
                Err(e) => ToolResult::error(format!("Task error: {e}")),
            };
        }

        // Terminal short-circuit: when the target window's WM_CLASS marks it
        // as a terminal emulator (Ghostty / Alacritty / kitty / …), skip the
        // AT-SPI path entirely. Terminals expose an editable text area that
        // AT-SPI `insertText` would aim at, but the write never reaches the
        // pty, so the user sees "type acknowledged but nothing appeared".
        // Try pty-master injection first (most reliable), then XTest key
        // synthesis. Either way the structured response reports
        // `path: "key_events"` so callers can verify the route taken.
        let pid_is_terminal = is_terminal_process(pid);
        let wm_class_is_terminal =
            tokio::task::spawn_blocking(move || crate::terminal::is_terminal_window(xid))
                .await
                .unwrap_or(false);
        if pid_is_terminal || wm_class_is_terminal {
            let text_len = text.chars().count();
            let text_t = text.clone();
            let foreground = delivery.is_foreground();
            let cursor_id = resolve_cursor_key(&args);
            let result = spawn_blocking_bounded(
                "type_text terminal",
                text_typing_budget(&text) + paced_extra(text_len, pacing),
                move || -> anyhow::Result<(&'static str, Option<crate::input::KeyboardDeliveryReport>)> {
                // pty-master injection is preferred — it skips the X event
                // queue entirely. Falls through to key events if the terminal
                // isn't reachable that way (descendant pty unresolvable).
                if inject_terminal_input(pid, xid, &text_t)? {
                    return Ok(("pty", None));
                }
                if foreground {
                    crate::interaction::with_x11_foreground(
                        xid,
                        crate::input::ForegroundOptions::keyboard(),
                        crate::interaction::session_policy().typing,
                        || crate::input::send_type_text_xtest_paced(&text_t, pacing),
                    )
                    .map(|(value, _report)| value)?;
                    return Ok(("key_events_fg", None));
                }
                // Background: real key events through the XI2 virtual master
                // keyboard (xterm/gnome-terminal accept them like physical input).
                match background_text_route(&cursor_id, pid, xid, &text_t, pacing)? {
                    Some(KeyRoute::Mpx(report)) => Ok((crate::input::MPX_UINPUT_PATH, Some(*report))),
                    _ => Ok(("background_unavailable", None)),
                }
            })
            .await;
            return match result {
                Ok(Ok(("background_unavailable", _))) => background_keyboard_refusal(atspi_up()),
                Ok(Ok((_, Some(report)))) => type_text_mpx_result(text_len, report),
                Ok(Ok((path, None))) => ToolResult::text(format!(
                    "Typed {text_len} character(s) (terminal emulator: pty/XTest key events)."
                ))
                .with_structured(type_text_structured(path, text_len, false)),
                Ok(Err(e)) => input_error_result(e),
                Err(e) => ToolResult::error(format!("Task error: {e}")),
            };
        }
        // Foreground means the caller explicitly permits activation: behave like
        // a user. Activate the window and confirm it holds the input focus,
        // GrabFocus the indexed element when one was given, then type REAL key
        // events via XTest. The AT-SPI EditableText probes below are skipped on
        // purpose: on large trees (LibreOffice) they stall for the full bus
        // timeout, Chromium/WebKitGTK echo them without the renderer seeing the
        // input, and for a spreadsheet cell / canvas they would target the
        // wrong widget anyway. The whole transaction is deadline-bounded.
        if delivery.is_foreground() {
            let text_f = text.clone();
            let element = token.clone();
            let result = spawn_blocking_bounded(
                "foreground type_text",
                text_typing_budget(&text) + paced_extra(text_len, pacing),
                move || {
                    crate::interaction::with_x11_foreground(
                        xid,
                        crate::input::ForegroundOptions::keyboard(),
                        crate::interaction::session_policy().typing,
                        || {
                            if let Some(element) = &element {
                                if !crate::atspi::focus_token(pid, element)? {
                                    anyhow::bail!(
                                        "AT-SPI Component.GrabFocus returned false for element {}",
                                        element.index
                                    );
                                }
                            }
                            crate::input::send_type_text_xtest_paced(&text_f, pacing)
                        },
                    )
                },
            )
            .await;
            return match result {
                Ok(Ok(((), report))) => {
                    let mut extra = serde_json::Map::new();
                    extra.insert("characters".into(), json!(text_len));
                    ToolResult::text(format!(
                        "Typed {text_len} character(s) as real key events \
                         (delivery_mode=foreground, focus_after={}); unconfirmed. Check the image.{}",
                        report.focus_after.as_str(),
                        report.focus_note()
                    ))
                    .with_structured(foreground_structured(
                        "key_events_fg",
                        report,
                        extra,
                    ))
                }
                Ok(Err(e)) => input_error_result(e),
                Err(e) => ToolResult::error(format!("Task error: {e}")),
            };
        }

        // With a focus-free real keyboard available, type where the widget
        // focus is — exactly what a physical keyboard does after the click that
        // focused the field. The blind AT-SPI editable search below can pick a
        // different editable of the app (it "succeeded" into GIMP's wrong entry
        // and VS Code's search box); it stays as the fallback for hosts without
        // the MPX route and for explicit element targets.
        if !delivery.is_foreground()
            && resolved_elem_idx.is_none()
            && crate::input::real_keyboard_input_available()
        {
            let text_b = text.clone();
            let cursor_id = resolve_cursor_key(&args);
            let result = spawn_blocking_bounded(
                "background type_text",
                text_typing_budget(&text) + paced_extra(text_len, pacing),
                move || background_text_route(&cursor_id, pid, xid, &text_b, pacing),
            )
            .await;
            match result {
                Ok(Ok(Some(KeyRoute::Mpx(report)))) => {
                    return type_text_mpx_result(text_len, *report)
                }
                Ok(Err(e)) => return input_error_result(e),
                Err(e) => return ToolResult::error(format!("Task error: {e}")),
                Ok(Ok(_)) => {}
            }
        }

        // Prefer the focused widget — the element the user just clicked. If a
        // NON-editable input holds keyboard focus (a spreadsheet cell, a
        // terminal, a canvas), the focus-free AT-SPI editable search below would
        // grab the wrong field (e.g. gnumeric's name box instead of the selected
        // cell, or skip a terminal entirely), so synth-type into the focused
        // widget instead: terminals via pty injection, everything else via
        // XSendEvent to the focused window. A focused *editable* (Some(true)) or
        // nothing focused (None) falls through to the existing AT-SPI-first flow.
        let focus_kind = tokio::task::spawn_blocking(move || {
            crate::atspi::focused_is_editable(pid).ok().flatten()
        })
        .await
        .ok()
        .flatten();
        if focus_kind == Some(false) {
            if !delivery.is_foreground() {
                // A spreadsheet cell / canvas / terminal holds the widget focus:
                // real key events aimed at this window are the only thing that
                // types there. The XI2 virtual master keyboard delivers them
                // without touching the user's focus; terminals take the pty.
                let text_b = text.clone();
                let cursor_id = resolve_cursor_key(&args);
                let result = spawn_blocking_bounded(
                    "background type_text",
                    text_typing_budget(&text) + paced_extra(text_len, pacing),
                    move || -> anyhow::Result<Option<KeyRoute>> {
                        if inject_terminal_input(pid, xid, &text_b)? {
                            return Ok(Some(KeyRoute::Terminal));
                        }
                        background_text_route(&cursor_id, pid, xid, &text_b, pacing)
                    },
                )
                .await;
                return match result {
                    Ok(Ok(Some(KeyRoute::Terminal))) => ToolResult::text(format!(
                        "Typed {text_len} character(s) into the focused terminal (pty)."
                    ))
                    .with_structured(type_text_structured("key_events", text_len, false)),
                    Ok(Ok(Some(KeyRoute::Mpx(report)))) => type_text_mpx_result(text_len, *report),
                    Ok(Ok(_)) => background_keyboard_refusal(atspi_up()),
                    Ok(Err(e)) => input_error_result(e),
                    Err(e) => ToolResult::error(format!("Task error: {e}")),
                };
            }
            let text_f = text.clone();
            let result = spawn_blocking_bounded(
                "foreground type_text",
                text_typing_budget(&text) + paced_extra(text_len, pacing),
                move || {
                    if inject_terminal_input(pid, xid, &text_f)? {
                        return Ok(());
                    }
                    // XTest (real input to the focused window), NOT XSendEvent: GTK/Qt
                    // drop synthetic key events, so a spreadsheet cell / canvas would
                    // stay empty. The click that gave this widget focus already put it
                    // under the X input focus, so XTest-to-focus lands correctly.
                    crate::interaction::with_x11_foreground(
                        xid,
                        crate::input::ForegroundOptions::keyboard(),
                        crate::interaction::session_policy().typing,
                        || crate::input::send_type_text_xtest_paced(&text_f, pacing),
                    )
                    .map(|(value, _report)| value)
                },
            )
            .await;
            return match result {
                Ok(Ok(())) => ToolResult::text(format!(
                    "Typed {text_len} character(s) into the focused widget."
                ))
                .with_structured(type_text_structured(
                    "key_events",
                    text_len,
                    false,
                )),
                Ok(Err(e)) => input_error_result(e),
                Err(e) => ToolResult::error(format!("Task error: {e}")),
            };
        }

        // Try AT-SPI EditableText first (focus-free, works for Qt6/GTK4).
        let text_clone = text.clone();
        let (atspi_result, guard) = match atspi_write(
            "type_text",
            text_typing_budget(&text),
            delivery,
            pid,
            xid,
            move || crate::atspi::type_into_editable_target(pid, &text_clone),
        )
        .await
        {
            Ok(result) => result,
            Err(error) => return error,
        };
        match atspi_result {
            Ok(written) => {
                // AT-SPI acknowledged the write; read the exact written
                // accessible back before claiming the text landed (ATK's
                // EditableText adaptor returns true unconditionally, so a
                // silent drop in Firefox/Gecko would otherwise report "Typed").
                let result = type_text_ax_result_verified(
                    pid,
                    None,
                    written,
                    &text,
                    "via AT-SPI",
                    delivery.is_foreground(),
                )
                .await;
                return attach_focus_guard(result, guard.as_ref());
            }
            Err(error) if crate::atspi::input_may_have_landed(&error) => {
                return atspi_text_outcome_unknown(delivery, &error);
            }
            _ => {
                // AT-SPI failed (no editable exposed). Qt5 doesn't expose widgets
                // when unfocused, so try the synthetic-focus workaround.
            }
        }

        // Qt5 workaround: send synthetic FocusIn to make Qt5's AT-SPI bridge
        // expose the widget tree, type via AT-SPI, then send FocusOut.
        // This doesn't change the X11 active window, so the test's focus check passes.
        let text_clone2 = text.clone();
        let qt5_result = spawn_blocking_bounded(
            "Qt5 type_text",
            text_typing_budget(&text) + paced_extra(text_len, pacing),
            move || {
                if !is_qt5_process(pid) {
                    anyhow::bail!("not a Qt5 process; synthetic-FocusIn bridge workaround skipped");
                }
                write_with_synthetic_focus(
                    || crate::input::send_focus_in(xid),
                    // Try AT-SPI again now that widgets should be exposed, and
                    // read back while synthetic focus still keeps them exposed.
                    || {
                        let written = crate::atspi::type_into_editable_target(pid, &text_clone2)?;
                        let chromium = is_chromium_embedder(pid);
                        let verdict = if chromium {
                            ReadbackVerdict::Unverifiable
                        } else {
                            crate::atspi::verify_typed(&written, &text_clone2)
                        };
                        Ok((chromium, verdict))
                    },
                    || crate::input::send_focus_out(xid),
                )
            },
        )
        .await;

        if let Ok(Ok(written)) = qt5_result {
            if let Some(result) =
                synthetic_focus_write_result(written, delivery, |(chromium_embedder, verdict)| {
                    type_text_verdict_result(
                        AxTypeContext {
                            chromium_embedder,
                            element_index: None,
                            text_len,
                            route: "via AT-SPI with focus workaround",
                            foreground: delivery.is_foreground(),
                        },
                        verdict,
                    )
                })
            {
                return result;
            }
            // AT-SPI still didn't work. Fall back to X11 XSendEvent.
        }

        // Track which path the final fallback chain took, so the
        // structured response stays honest. The closure can't borrow
        // a local mutably across `spawn_blocking`, so funnel the
        // decision through the success type instead.
        // delivery_mode: background (default) = focus-free AT-SPI / XSendEvent;
        // foreground = activate the window (EWMH), then synthesize REAL key
        // events to it via XTest — the escalation when background didn't land
        // (e.g. a GTK dialog whose widget ignores synthetic XSendEvent keys).
        enum FallbackOutcome {
            Ax(crate::atspi::WrittenEditable),
            Mpx(Box<crate::input::KeyboardDeliveryReport>),
            Path(&'static str),
            BackgroundUnavailable,
        }
        let cursor_id = resolve_cursor_key(&args);
        let text_fallback = text.clone();
        let result = spawn_blocking_bounded(
            "type_text",
            text_typing_budget(&text) + paced_extra(text_len, pacing),
            move || -> anyhow::Result<FallbackOutcome> {
                // Terminals: write to the pty master (focus-free, below the toolkit).
                if inject_terminal_input(pid, xid, &text_fallback)? {
                    return Ok(FallbackOutcome::Path("key_events"));
                }
                // GUI apps: X11 only routes keystrokes to the *focused* toplevel's
                // focused widget, so background XSendEvent typing doesn't land. Fill
                // the editable field via AT-SPI instead — focus-free and toolkit-
                // agnostic. Fall back to Tk send or XSendEvent when no a11y field is exposed.
                match crate::atspi::insert_text_target(pid, &text_fallback) {
                    Ok(Some(written)) => return Ok(FallbackOutcome::Ax(written)),
                    // Sent and failed: Tk send or key events would type it twice.
                    Err(error) if crate::atspi::input_may_have_landed(&error) => return Err(error),
                    _ => {}
                }
                // Tk apps: use Tk's `send` command (no AT-SPI bridge, so AT-SPI above
                // returned false). This is the Tk-specific override, like CDP for Chromium.
                if crate::input::inject_tk_send(&text_fallback).unwrap_or(false) {
                    return Ok(FallbackOutcome::Path("key_events"));
                }
                if delivery.is_foreground() {
                    crate::interaction::with_x11_foreground(
                        xid,
                        crate::input::ForegroundOptions::keyboard(),
                        crate::interaction::session_policy().typing,
                        || crate::input::send_type_text_xtest_paced(&text_fallback, pacing),
                    )
                    .map(|(value, _report)| value)?;
                    return Ok(FallbackOutcome::Path("key_events_fg"));
                }
                // No a11y editable, no pty: real key events through the XI2 virtual
                // master keyboard are the last focus-free route.
                match background_text_route(&cursor_id, pid, xid, &text_fallback, pacing)? {
                    Some(KeyRoute::Mpx(report)) => Ok(FallbackOutcome::Mpx(report)),
                    _ => Ok(FallbackOutcome::BackgroundUnavailable),
                }
            },
        )
        .await;
        let mode_label = if delivery.is_foreground() {
            "foreground"
        } else {
            "background"
        };
        match result {
            // Verify the exact written accessible via read-back (and apply the
            // stricter Chromium AX-echo escalation where appropriate).
            Ok(Ok(FallbackOutcome::Ax(written))) => {
                type_text_ax_result_verified(
                    pid,
                    None,
                    written,
                    &text,
                    &format!("via X11, delivery_mode={mode_label}"),
                    delivery.is_foreground(),
                )
                .await
            }
            Ok(Ok(FallbackOutcome::BackgroundUnavailable)) => {
                background_keyboard_refusal(atspi_up())
            }
            Ok(Ok(FallbackOutcome::Mpx(report))) => type_text_mpx_result(text_len, *report),
            Ok(Ok(FallbackOutcome::Path(path))) => ToolResult::text(format!(
                "Typed {text_len} character(s) (via X11, delivery_mode={mode_label})."
            ))
            .with_structured(type_text_structured(path, text_len, false)),
            Ok(Err(e)) if crate::atspi::input_may_have_landed(&e) => {
                atspi_text_outcome_unknown(delivery, &e)
            }
            Ok(Err(e)) => input_error_result(e),
            Err(e) => ToolResult::error(format!("Task error: {e}")),
        }
    }
}

/// Background text delivery through the XI2 virtual master keyboard. `None`
/// when the host has no such route (Xvfb, no `/dev/uinput`); a uinput
/// permission error propagates so the tool can attach the operator hint.
fn background_text_route(
    cursor_id: &str,
    pid: u32,
    xid: u64,
    text: &str,
    pacing: crate::input::TypePacing,
) -> anyhow::Result<Option<KeyRoute>> {
    if !crate::input::real_keyboard_input_available() {
        return Ok(None);
    }
    match crate::input::focus_guard::guarded(Some(pid), || {
        background_virtual_text(cursor_id, pid, xid, text, pacing)
    }) {
        Ok((mut report, guard)) => {
            report.focus_guard = guard;
            Ok(Some(KeyRoute::Mpx(Box::new(report))))
        }
        Err(error) if crate::input::is_uinput_unavailable(&error) => Err(error),
        Err(error) if is_popup_keyboard_grab(&error) => Err(error),
        Err(error) => {
            tracing::warn!(pid, "MPX keyboard text delivery failed: {error}");
            Err(error.context("virtual master keyboard delivery failed"))
        }
    }
}

/// `type_text` result for a delivery through the virtual master keyboard.
fn type_text_mpx_result(
    text_len: usize,
    report: crate::input::KeyboardDeliveryReport,
) -> ToolResult {
    let mut structured = type_text_structured(report.path, text_len, false);
    for (key, value) in report.to_json().as_object().into_iter().flatten() {
        structured[key] = value.clone();
    }
    structured["delivery_mode"] = json!("background");
    let outcome = if report.skipped_characters.is_empty() {
        format!("Typed {text_len} character(s)")
    } else {
        "Partial typing result".to_owned()
    };
    let mut text = format!(
        "{outcome} as real key events {} (delivery_mode=background); \
         unconfirmed. Check the image.",
        report.route_phrase()
    );
    if !report.skipped_characters.is_empty() {
        text.push_str(&format!(
            " {} character(s) had no keycode in the current keymap and were skipped: {:?}.",
            report.skipped_characters.len(),
            report.skipped_characters.iter().collect::<String>()
        ));
    }
    if !report.virtual_focus_held || !report.delivery_confirmed {
        structured["effect"] = json!("suspected_noop");
        text.push_str(
            " Warning: the target lost the virtual keyboard's focus or the server did \
             not confirm the last key; the text may not have landed.",
        );
    }
    text.push_str(&report.delivery_notes());
    let result = if report.skipped_characters.is_empty() {
        ToolResult::text(text)
    } else {
        ToolResult::error(text)
    };
    result.with_structured(structured)
}

#[cfg(test)]
#[test]
fn mpx_type_text_with_skipped_characters_is_an_error() {
    let report = |skipped_characters: Vec<char>| crate::input::KeyboardDeliveryReport {
        virtual_focus_held: true,
        core_focus_unchanged: true,
        delivery_confirmed: true,
        key_events: 2,
        skipped_characters,
        focus_guard: None,
        released_stuck: Vec::new(),
        path: crate::input::MPX_UINPUT_PATH,
        grab_popup: None,
    };
    assert_eq!(type_text_mpx_result(2, report(Vec::new())).is_error, None);
    let skipped = type_text_mpx_result(2, report(vec!['約']));
    assert_eq!(skipped.is_error, Some(true));
    assert!(!format!("{:?}", skipped.content).contains("Typed 2 character(s)"));
    assert_eq!(
        skipped.structured_content.unwrap()["skipped_characters"],
        "約"
    );
}
