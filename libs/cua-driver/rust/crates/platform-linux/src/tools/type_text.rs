// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::interaction::{recorded, sent};
use async_trait::async_trait;
use cua_driver_contract::TypeTextInput;
use cua_driver_core::action_record::{ActionTransport, ActualDelivery};
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef},
    tool_args::parse_typed_projection,
};
use serde_json::{json, Value};
use std::{fs, sync::Arc};

use super::impl_::{
    announce_keyboard_target, atspi_text_outcome_unknown, atspi_up, atspi_write,
    attach_focus_guard, background_keyboard_refusal, background_virtual_text,
    coordinate_frame_is_desktop, coordinate_frame_schema, focus_by_pixel,
    focus_hyprland_foreground, focus_nested_inject_target, foreground_structured,
    inject_terminal_input, input_error_result, invalid_pointer_arguments, is_chromium_embedder,
    is_terminal_process, is_webkitgtk_embedder, keys_refused_for_focused_app_while_action_runs,
    keys_refused_while_action_runs, named_session_cursor_key, plugin_action, plugin_refusal,
    position_named_session_keyboard_cursor, prove_token_element, refuse_if_disabled,
    resolve_cursor_key, spawn_blocking_bounded, stale_observed_element, text_typing_budget,
    unavailable_chromium_background, unavailable_webkit_keyboard_background, values_agree,
    with_cleanup_warning, KeyRoute, ToolState,
};

/// What the Qt5 synthetic-focus workaround did: the AT-SPI write's own
/// outcome, and the error of the FocusOut sent after it, if any.
struct SyntheticFocusWrite {
    write: anyhow::Result<()>,
    focus_out: Option<anyhow::Error>,
}

/// Send FocusIn (Qt5 exposes its widget tree only to a focused window),
/// write, then FocusOut. A failed FocusOut is kept beside the write's
/// outcome instead of replacing it: the write may already have landed.
fn write_with_synthetic_focus(
    focus_in: impl FnOnce() -> anyhow::Result<()>,
    write: impl FnOnce() -> anyhow::Result<()>,
    focus_out: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<SyntheticFocusWrite> {
    focus_in()?;
    std::thread::sleep(std::time::Duration::from_millis(100));
    let write = write();
    let focus_out = focus_out().err();
    Ok(SyntheticFocusWrite { write, focus_out })
}

/// The result of a synthetic-focus write, or `None` when nothing was written
/// and the caller may try its next route. A write that landed or may have
/// landed ends the call; a failed FocusOut is a warning on that result.
fn synthetic_focus_write_result(
    written: SyntheticFocusWrite,
    delivery: crate::input::delivery::DeliveryMode,
    delivered: impl FnOnce() -> ToolResult,
) -> Option<ToolResult> {
    let result = match &written.write {
        Ok(()) => delivered(),
        Err(error) => write_outcome(error, delivery)?,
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
        synthetic_focus_write_result(written, DeliveryMode::BackgroundPreferred, || {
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

    let declined = attempt(Err(crate::atspi::native::WriteDeclined("InsertText").into())).unwrap();
    assert_eq!(
        declined.structured_content.unwrap()["code"],
        "atspi_declined"
    );
    // Nothing written: the next route may run.
    assert!(attempt(Err(anyhow::anyhow!("no editable exposed"))).is_none());
}

/// `wayland::type_text_focused`, one call per character when `pacing` is
/// positive. Wayland backends send a whole string in one request, so the
/// default needs no batching here.
fn wayland_focused_paced(
    text: &str,
    pacing: crate::input::TypePacing,
) -> anyhow::Result<cua_driver_core::action_record::ActionTransport> {
    if pacing.is_batched() {
        return crate::wayland::type_text_focused(text);
    }
    crate::wayland::type_text_focused_paced(text, std::time::Duration::from_millis(pacing.delay_ms))
}

/// Extra call time a paced `type_text` needs on top of [`text_typing_budget`].
fn paced_extra(chars: usize, pacing: crate::input::TypePacing) -> std::time::Duration {
    std::time::Duration::from_millis(pacing.delay_ms.saturating_mul(chars as u64))
}

/// Structured payload for a `type_text` response. Keeps the legacy
/// `path`/`characters`/`verified` fields for back-compat and adds the cross-tool
/// `effect` tri-state. Linux's AT-SPI `insertText` return value acknowledges
/// the method call but does not read the widget value back, so it and every
/// keystroke / XSendEvent / XTest / Wayland rung are `"unverifiable"` (the
/// caller confirms through a separate observation). No escalation is
/// attached to a successful delivery: the public projection renders one as
/// `delivery_failed`, which is wrong for text that landed but was not read
/// back. Mirrors the macOS `type_text` contract.
fn type_text_structured(path: &str, characters: usize, verified: bool) -> Value {
    json!({
        "path": path,
        "characters": characters,
        "verified": verified,
        "effect": if verified { "confirmed" } else { "unverifiable" },
    })
}

/// Structured payload for the Electron/Chromium AX-echo case: the AT-SPI
/// `insertText` rung returned success on a Chromium embedder, but on those
/// surfaces the a11y bridge can accept and echo the write while the renderer
/// never observes it — so a path=="ax" "confirm" is a shim echo, not ground
/// truth. Mirrors the macOS `type_text` `ax_echo_surface` branch: report
/// effect:"unverifiable" + escalation:{recommended:"px"} (a renderer-focus
/// problem — pixel-focus the field, not foreground-activate it).
fn type_text_structured_electron(text_len: usize) -> Value {
    json!({
        "path": "ax",
        "characters": text_len,
        "verified": false,
        "effect": "unverifiable",
        "escalation": {
            "recommended": "px",
            "reason": "Electron/web surface — the AX write was echoed but the \
                       renderer may not have observed it. Confirm via the screenshot; \
                       if it didn't land, re-type with the element px action (pass x,y \
                       to pixel-focus the field, then type)."
        }
    })
}

/// [`type_text_ax_result`] for an element-addressed insert: the snapshot
/// object is read back (as `set_value` does) and, when the typed text is now
/// part of its value, the result is `effect: confirmed` with a
/// `value_readback` evidence item instead of `unverifiable`.
async fn type_text_ax_result_verified(
    pid: u32,
    token: crate::atspi::TokenElement,
    text: &str,
    route: &str,
) -> ToolResult {
    let text_len = text.chars().count();
    if is_chromium_embedder(pid) {
        return type_text_ax_result(pid, text_len, route);
    }
    let idx = token.index;
    let readback = tokio::task::spawn_blocking(move || crate::atspi::read_value_token(&token))
        .await
        .ok()
        .flatten();
    type_text_readback_result(pid, idx, text, route, readback)
}

/// The typed text is confirmed when the element's fresh value contains it
/// (an insert at the caret) or agrees with it numerically (a spin button
/// that reformats "-40" as "-40.0").
fn type_text_readback_result(
    pid: u32,
    idx: usize,
    text: &str,
    route: &str,
    readback: Option<String>,
) -> ToolResult {
    let text_len = text.chars().count();
    match readback {
        Some(seen)
            if !text.trim().is_empty() && (seen.contains(text) || values_agree(text, &seen)) =>
        {
            let shown: String = seen.chars().take(200).collect();
            ToolResult::text(format!(
                "Typed {text_len} character(s) into element [{idx}] ({route}); it reads back '{shown}'."
            ))
            .with_structured(json!({
                "path": "ax",
                "characters": text_len,
                "verified": true,
                "effect": "confirmed",
                "readback": shown,
                "evidence": [{
                    "kind": "value_readback",
                    "detail": format!("element [{idx}] reads back the typed text"),
                }],
            }))
        }
        Some(seen) => {
            let mut result = type_text_ax_result(pid, text_len, route);
            let shown: String = seen.chars().take(200).collect();
            if let Some(structured) = result.structured_content.as_mut() {
                structured["readback"] = json!(shown);
            }
            result
                .content
                .push(cua_driver_core::protocol::Content::text(format!(
                    "The element reads back '{shown}', which does not contain the typed text; \
                 confirm with get_window_state."
                )));
            result
        }
        None => type_text_ax_result(pid, text_len, route),
    }
}

#[cfg(test)]
mod type_text_readback_tests {
    use super::*;

    #[test]
    fn typed_text_is_confirmed_only_when_read_back() {
        let confirmed =
            type_text_readback_result(1, 3, "-40", "via targeted AT-SPI", Some("-40.0".into()));
        let s = confirmed.structured_content.clone().unwrap();
        assert_eq!(s["effect"], "confirmed");
        assert_eq!(s["verified"], true);
        assert_eq!(s["evidence"][0]["kind"], "value_readback");
        let contained = type_text_readback_result(1, 3, "ab", "r", Some("xxabyy".into()));
        assert_eq!(contained.structured_content.unwrap()["effect"], "confirmed");
        let mismatch = type_text_readback_result(1, 3, "ab", "r", Some("zz".into()));
        let s = mismatch.structured_content.unwrap();
        assert_eq!(s["effect"], "unverifiable");
        assert_eq!(s["readback"], "zz");
        let blind = type_text_readback_result(1, 3, "ab", "r", None);
        assert_eq!(blind.structured_content.unwrap()["effect"], "unverifiable");
    }
}

/// Build the success `ToolResult` for an AT-SPI insert. The EditableText
/// method's boolean is a delivery acknowledgement, not a fresh value readback,
/// so native widgets remain `unverifiable`. Chromium embedders additionally
/// recommend the pixel rung because their accessibility bridge can acknowledge
/// a write the renderer never observes.
fn type_text_ax_result(pid: u32, text_len: usize, route: &str) -> ToolResult {
    if is_chromium_embedder(pid) {
        return ToolResult::text(format!(
            "📨 Sent (unverified) {text_len} character(s) ({route}). — Electron/web \
             surface: the AX layer accepts and echoes the write but the renderer may \
             not have observed it, so the driver cannot confirm via AX. Verify via the \
             screenshot; if it didn't land, re-type with the px form (pass x,y to \
             pixel-focus the field)."
        ))
        .with_structured(type_text_structured_electron(text_len));
    }
    ToolResult::text(format!("Typed {text_len} character(s) ({route})."))
        .with_structured(type_text_structured("ax", text_len, false))
}

/// Qt5 maps its own GUI library; only then is the synthetic-FocusIn bridge
/// workaround in `type_text` worth two extra AT-SPI walks.
fn is_qt5_process(pid: u32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/maps"))
        .map(|maps| maps.contains("libQt5Gui") || maps.contains("libQt5Widgets"))
        .unwrap_or(false)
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
            let wayland = crate::session::is_wayland();
            let result = spawn_blocking_bounded(
                "desktop type_text",
                text_typing_budget(&text) + paced_extra(text.chars().count(), pacing),
                move || {
                    if wayland {
                        wayland_focused_paced(&text, pacing)
                    } else {
                        crate::input::send_type_text_xtest_paced(&text, pacing)
                            .map(|()| ActionTransport::LinuxXTest)
                    }
                },
            )
            .await;
            return match result {
                Ok(Ok(transport)) => crate::interaction::recorded(
                    ToolResult::text("Typed text into the focused desktop application.")
                        .with_structured(json!({"scope":"desktop","effect":"unverifiable"})),
                    "type_text",
                    &args,
                    transport,
                    ActualDelivery::NotApplicable,
                ),
                Ok(Err(error)) => input_error_result(error),
                Err(error) => ToolResult::error(format!("Task error: {error}")),
            };
        }
        let pid = args.u64_or("pid", 0) as u32;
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

        // Use the same inventory and ambiguity rules as key gestures.
        let (pid, xid) = match super::impl_::input_window(pid, xid_opt).await {
            Ok(target) => target,
            Err(refusal) => return refusal,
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
        let plan = crate::interaction::Planned::new(
            crate::interaction::Gesture::Text,
            crate::input::delivery::DeliveryMode::from_args(&args),
        )
        .admit();
        let delivery = plan.delivery();
        let px = args.get("x").and_then(Value::as_f64);
        let py = args.get("y").and_then(Value::as_f64);
        if px.is_some() != py.is_some() {
            return invalid_pointer_arguments(
                "type_text",
                "pass x and y together to focus a point",
            );
        }
        if px.is_some() && token.is_some() {
            return invalid_pointer_arguments("type_text", "pass one element token or a point");
        }
        let point = px.zip(py);
        let text_len = text.chars().count();
        let budget = text_typing_budget(&text) + paced_extra(text_len, pacing);
        let semantic = |result| {
            recorded(
                result,
                "type_text",
                &args,
                ActionTransport::LinuxAtSpiValue,
                ActualDelivery::Background,
            )
        };
        let isolated_top = plan.isolated() && point.is_none() && token.is_none();
        if !isolated_top {
            if let Some(refusal) = unavailable_chromium_background(pid, delivery) {
                return refusal;
            }
            if (token.is_some() || point.is_some()) && !plan.injected() {
                if let Some(refusal) = unavailable_webkit_keyboard_background(pid, delivery) {
                    return refusal;
                }
            }
        }
        if plan.plugin() && xid_opt.is_none() {
            return plugin_refusal(plan, "an exact window_id is required");
        }
        if plan.is_native()
            && !plan.injected()
            && !isolated_top
            && !delivery.is_foreground()
            && token.is_none()
        {
            return focused_only();
        }
        position_named_session_keyboard_cursor(
            &self.state,
            &args,
            pid,
            xid,
            token.clone(),
            point,
            true,
        )
        .await;

        // One attempt on the exact editable. A renderer can echo a write
        // without observing the keystrokes, so use its explicit key route.
        let renderer_keys = plan.is_native()
            && (delivery.is_foreground() || plan.injected())
            && (is_chromium_embedder(pid) || is_webkitgtk_embedder(pid));
        if let Some(element) = token.clone().filter(|_| !renderer_keys) {
            let text_at = text.clone();
            let target = element.clone();
            let (attempt, guard) =
                match atspi_write("type_text", budget, delivery, pid, xid, move || {
                    crate::atspi::type_into_token(pid, &target, &text_at)
                })
                .await
                {
                    Ok(result) => result,
                    Err(error) => return error,
                };
            match attempt {
                Ok(()) => {
                    let result =
                        type_text_ax_result_verified(pid, element, &text, "via targeted AT-SPI")
                            .await;
                    return semantic(attach_focus_guard(result, guard.as_ref()));
                }
                Err(error) => {
                    if let Some(refusal) =
                        stale_observed_element("type_text", element.index, &error)
                    {
                        return refusal;
                    }
                    if let Some(terminal) = write_outcome(&error, delivery) {
                        return terminal;
                    }
                }
            }
        }

        if plan.plugin() {
            if !isolated_top && !plan.plugin_foreground() {
                return focused_only();
            }
            match crate::wayland::hyprland_input::text_actions(&text) {
                Ok(keys) if !keys.is_empty() => {}
                Ok(_) => return plugin_refusal(plan, "text must not be empty"),
                Err(error) => return plugin_refusal(plan, error.to_string()),
            }
            if plan.plugin_foreground() {
                if let Err(error) = focus_hyprland_foreground(
                    plan,
                    &self.state,
                    &args,
                    pid,
                    xid,
                    token.clone(),
                    point,
                )
                .await
                {
                    return error;
                }
                if named_session_cursor_key(&args).is_none() {
                    announce_keyboard_target(&args, pid, xid, token.clone(), point).await;
                }
            }
            return plugin_action(
                plan,
                &args,
                pid,
                xid,
                crate::wayland::hyprland_input::Command::Text(text),
            )
            .await;
        }
        if plan.injected() {
            if let Err(error) =
                focus_nested_inject_target(&self.state, &args, pid, xid, token, point).await
            {
                return error;
            }
            return match spawn_blocking_bounded("type_text", budget, move || {
                crate::wayland::inject_type_text(pid, xid, &text)
            })
            .await
            {
                Ok(Ok(())) => sent(
                    "type_text",
                    &args,
                    ActionTransport::LinuxCuaCompositorInject,
                    ActualDelivery::Background,
                    format!("Typed {text_len} character(s) via cua-compositor."),
                ),
                Ok(Err(error)) => input_error_result(error),
                Err(error) => ToolResult::error(format!("Task error: {error}")),
            };
        }
        if plan.is_native() && !delivery.is_foreground() {
            return focused_only();
        }
        if let Some(point) = point {
            if let Err(error) = focus_by_pixel(
                &self.state,
                pid,
                Some(xid),
                point,
                delivery.is_foreground(),
                &args,
                args.bool_or("from_zoom", false),
            )
            .await
            {
                return error;
            }
        }

        // Window-scoped keyboard delivery runs only after the native target
        // has been confirmed. All backends share one completion path.
        let terminal = !plan.is_native()
            && (is_terminal_process(pid)
                || tokio::task::spawn_blocking(move || crate::terminal::is_terminal_window(xid))
                    .await
                    .unwrap_or(false));
        if delivery.is_foreground() || terminal || crate::input::real_keyboard_input_available() {
            let cursor = resolve_cursor_key(&args);
            let result = spawn_blocking_bounded(
                "type_text",
                budget,
                move || -> anyhow::Result<Option<KeyRoute>> {
                    let focus = || -> anyhow::Result<()> {
                        if let Some(element) = &token {
                            anyhow::ensure!(
                                crate::atspi::focus_token(pid, element)?,
                                "AT-SPI Component.GrabFocus returned false for element {}",
                                element.index
                            );
                        }
                        Ok(())
                    };
                    if plan.is_native() {
                        return plan.foreground(pid, xid, || {
                            focus()?;
                            wayland_focused_paced(&text, pacing)
                                .map(|sender| Some(KeyRoute::Native(sender)))
                        });
                    }
                    if terminal && inject_terminal_input(pid, xid, &text)? {
                        return Ok(Some(KeyRoute::Terminal));
                    }
                    if delivery.is_foreground() {
                        let options = if terminal {
                            crate::input::ForegroundOptions::pointer()
                        } else {
                            crate::input::ForegroundOptions::keyboard()
                        };
                        return plan
                            .x11(xid, options, || {
                                focus()?;
                                crate::input::send_type_text_xtest_paced(&text, pacing)
                            })
                            .map(|((), report)| Some(KeyRoute::Foreground(report)));
                    }
                    if !crate::input::real_keyboard_input_available() {
                        return Ok(None);
                    }
                    let (mut report, guard) =
                        crate::input::focus_guard::guarded(Some(pid), || {
                            focus()?;
                            background_virtual_text(&cursor, pid, xid, &text, pacing)
                        })?;
                    report.focus_guard = guard;
                    Ok(Some(KeyRoute::Mpx(Box::new(report))))
                },
            )
            .await;
            let route = match result {
                Ok(Ok(Some(route))) => route,
                Ok(Ok(None)) => return background_keyboard_refusal(atspi_up()),
                Ok(Err(error)) => {
                    return resolved_elem_idx
                        .and_then(|idx| stale_observed_element("type_text", idx, &error))
                        .unwrap_or_else(|| input_error_result(error))
                }
                Err(error) => return ToolResult::error(format!("Task error: {error}")),
            };
            return match route {
                KeyRoute::Mpx(report) => {
                    let transport = report.transport();
                    recorded(
                        type_text_mpx_result(text_len, *report),
                        "type_text",
                        &args,
                        transport,
                        ActualDelivery::Background,
                    )
                }
                KeyRoute::Foreground(report) => {
                    let mut extra = serde_json::Map::new();
                    extra.insert("characters".into(), json!(text_len));
                    recorded(ToolResult::text(format!("Typed {text_len} character(s) (delivery_mode=foreground, focus_after={}).{}",report.focus_after.as_str(),report.focus_note()))
                        .with_structured(foreground_structured("key_events_fg",report,extra)),"type_text",&args,ActionTransport::LinuxXTest,ActualDelivery::Foreground)
                }
                KeyRoute::Terminal => sent(
                    "type_text",
                    &args,
                    ActionTransport::LinuxPty,
                    ActualDelivery::Background,
                    format!("Typed {text_len} character(s) into the terminal."),
                ),
                KeyRoute::Native(transport) => sent(
                    "type_text",
                    &args,
                    transport,
                    ActualDelivery::Foreground,
                    format!("Typed {text_len} character(s)."),
                ),
                KeyRoute::Synthetic => unreachable!("text does not use XSendEvent"),
            };
        }

        // With no virtual keyboard, an explicit token may never fall
        // through to another editable in the same application.
        if token.is_some() {
            return background_keyboard_refusal(atspi_up());
        }
        if matches!(
            tokio::task::spawn_blocking(move || crate::atspi::focused_is_editable(pid)).await,
            Ok(Ok(Some(false)))
        ) {
            return background_keyboard_refusal(atspi_up());
        }
        let value = text.clone();
        let (attempt, guard) =
            match atspi_write("type_text", budget, delivery, pid, xid, move || {
                crate::atspi::type_into_editable(pid, &value)
            })
            .await
            {
                Ok(result) => result,
                Err(error) => return error,
            };
        match attempt {
            Ok(()) => {
                return semantic(attach_focus_guard(
                    type_text_ax_result(pid, text_len, "via AT-SPI"),
                    guard.as_ref(),
                ))
            }
            Err(error) => {
                if let Some(result) = write_outcome(&error, delivery) {
                    return result;
                }
            }
        }

        // Qt5 may expose no editable until the window receives synthetic
        // FocusIn. This is only reachable before a write was attempted.
        if is_qt5_process(pid) {
            let result = spawn_blocking_bounded("Qt5 type_text", budget, move || {
                write_with_synthetic_focus(
                    || crate::input::send_focus_in(xid),
                    || crate::atspi::type_into_editable(pid, &text),
                    || crate::input::send_focus_out(xid),
                )
            })
            .await;
            match result {
                Ok(Ok(written)) => {
                    if let Some(result) = synthetic_focus_write_result(written, delivery, || {
                        semantic(type_text_ax_result(
                            pid,
                            text_len,
                            "via AT-SPI with focus workaround",
                        ))
                    }) {
                        return result;
                    }
                }
                Ok(Err(error)) => return input_error_result(error),
                Err(error) => return ToolResult::error(format!("Task error: {error}")),
            }
        }
        background_keyboard_refusal(atspi_up())
    }
}

fn focused_only() -> ToolResult {
    crate::input::delivery::background_unavailable_error(
        crate::input::delivery::BackgroundUnavailable::FocusedInputOnly,
    )
}

/// Only an error before the mutating call permits another route.
fn write_outcome(
    error: &anyhow::Error,
    delivery: crate::input::delivery::DeliveryMode,
) -> Option<ToolResult> {
    if crate::atspi::input_may_have_landed(error) {
        Some(atspi_text_outcome_unknown(delivery, error))
    } else if error.is::<crate::atspi::native::WriteDeclined>() {
        Some(
            ToolResult::error(error.to_string())
                .with_structured(json!({"code":"atspi_declined","effect":"refused"})),
        )
    } else {
        None
    }
}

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
