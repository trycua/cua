// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::input::action::foreground_budget;
use crate::input::delivery::input_error_result;
use async_trait::async_trait;
use cua_driver_core::action_record::{ActionTransport, ActualDelivery};
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef},
};
use serde_json::{json, Value};
use std::sync::Arc;

use crate::atspi::native::{OptionPick, OptionPickSent};

use super::impl_::{
    atspi_write, attach_focus_guard, background_virtual_key, background_virtual_text,
    keys_refused_while_action_runs, non_ax_escalation, position_named_session_keyboard_cursor,
    prove_token_element, refuse_if_disabled, resolve_cursor_key, resolve_element_local_coords,
    spawn_blocking_bounded, stale_observed_element, values_agree, window_local_to_screen,
    with_cleanup_warning, ToolState,
};
use crate::input::action::x11_pixel_click;
use crate::layout::space::Point;

// ── set_value ─────────────────────────────────────────────────────────────────

pub struct SetValueTool {
    pub(crate) state: Arc<ToolState>,
}
static SV_DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

struct ParsedSetValue {
    pid: u32,
    value: String,
    resolved:
        cua_driver_core::element_token::ResolvedElement<crate::atspi::snapshot::CachedElement>,
    xid: u64,
}

impl SetValueTool {
    fn parse_args(&self, args: &Value) -> Result<ParsedSetValue, ToolResult> {
        use cua_driver_core::tool_args::ArgsExt;
        let pid = args.require_u32("pid")?;
        let value = match args.get("value") {
            Some(Value::String(text)) => text.clone(),
            Some(Value::Number(number)) => number.to_string(),
            _ => {
                return Err(
                    ToolResult::error("set_value: 'value' must be a string or a number.")
                        .with_structured(json!({ "code": "invalid_arguments" })),
                );
            }
        };
        let resolved = self.state.snapshots.resolve(pid as i32, args)?;
        let xid = match &resolved {
            cua_driver_core::element_token::ResolvedElement::Element { window_id, .. } => {
                *window_id
            }
            _ => {
                return Err(ToolResult::error(
                    "set_value requires element_token to address the target element.",
                ));
            }
        };
        Ok(ParsedSetValue {
            pid,
            value,
            resolved,
            xid,
        })
    }

    pub(super) fn validate_args(&self, args: &Value) -> Result<(), ToolResult> {
        self.parse_args(args).map(|_| ())
    }
}

#[async_trait]
impl Tool for SetValueTool {
    fn def(&self) -> &ToolDef {
        SV_DEF.get_or_init(|| ToolDef {
            name: "set_value".into(),
            description: "Set value of an AT-SPI element via SetValue action.".into(),
            input_schema: json!({
                "type":"object","required":["value"],"properties":{
                    "session": cua_driver_core::tool_schema::session_schema(),
                    "pid":{"type":"integer","description":"Target process ID. Optional with element_token (the token carries the pid)."},
                    "window_id":{"type":"integer","description":"Omit when element_token is supplied (the token carries it)."},
                    "element_token": cua_driver_core::tool_schema::element_token_schema(),
                    "value":{"type":"string","description":"New value. Written through AT-SPI EditableText/Value when the element exposes them; otherwise (GTK2 spin scales, VCL spin buttons) the field is clicked with the session's real pointer, its text selected and replaced through the virtual keyboard and committed with Tab, then read back."},
                    "delivery_mode": crate::input::delivery::delivery_mode_schema()
                },"additionalProperties":false
            }),
            read_only: false, destructive: true, idempotent: false, open_world: true,
        })
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let ParsedSetValue {
            pid,
            value,
            resolved,
            xid,
        } = match self.parse_args(&args) {
            Ok(parsed) => parsed,
            Err(e) => return e,
        };
        if let Some(refusal) = keys_refused_while_action_runs(pid, xid).await {
            return refusal;
        }
        let token = match prove_token_element(pid, &resolved, "set_value").await {
            Ok(Some(token)) => token,
            Ok(None) => {
                return ToolResult::error(
                    "set_value requires element_token to address the target element.",
                )
            }
            Err(refusal) => return refusal,
        };
        if let Some(refusal) = refuse_if_disabled(pid, &resolved, "set_value").await {
            return refusal;
        }
        let idx = token.index;
        let value_for_task = value.clone();
        let xid_opt = Some(xid);
        let plan = crate::interaction::Planned::new(
            crate::interaction::Gesture::SetValue,
            crate::input::delivery::DeliveryMode::from_args(&args),
        )
        .admit();
        let delivery = plan.delivery();
        let semantic = |result| {
            crate::interaction::recorded(
                result,
                "set_value",
                &args,
                ActionTransport::LinuxAtSpiValue,
                ActualDelivery::Background,
            )
        };
        let cursor_id = resolve_cursor_key(&args);
        position_named_session_keyboard_cursor(
            &self.state,
            &args,
            pid,
            xid,
            Some(token.clone()),
            None,
            true,
        )
        .await;
        // 1. Focus-free accessibility write on the exact snapshot object.
        let target = token.clone();
        let (ax, guard) = match atspi_write(
            "set_value",
            foreground_budget(0),
            delivery,
            pid,
            xid,
            move || crate::atspi::write_token_value(pid, &target, &value_for_task),
        )
        .await
        {
            Ok(result) => result,
            Err(error) => return error,
        };
        let ax_error = match ax {
            Ok(option) => {
                let target = token.clone();
                let readback =
                    tokio::task::spawn_blocking(move || crate::atspi::read_value_token(&target))
                        .await
                        .ok()
                        .flatten();
                return semantic(set_value_result(
                    idx,
                    option.as_deref().unwrap_or(&value),
                    "ax",
                    readback,
                    guard.as_ref(),
                ));
            }
            Err(error) if crate::atspi::input_may_have_landed(&error) => {
                return super::impl_::atspi_outcome_unknown(format!("set_value was sent but its result is unknown. Check the value before retrying. {error}"),ActionTransport::LinuxAtSpiValue,delivery,Some(error.to_string()));
            }
            Err(error) if crate::atspi::native::is_no_value_route(&error) => error,
            Err(error) if crate::atspi::native::is_no_such_option(&error) => {
                return no_such_option_result(idx, &error)
            }
            Err(error) if error.is::<OptionPickSent>() => {
                let readback = read_back(token).await;
                return semantic(pick_sent_result(idx, &value, "ax", readback, &error));
            }
            Err(error) => {
                return stale_observed_element("set_value", idx, &error)
                    .unwrap_or_else(|| input_error_result(error))
            }
        };
        // 2. No accessibility write route. A combo box is opened with a click
        //    and the option picked from its popup (whose items only exist and
        //    act while it is open), then the popup is closed. Anything else is
        //    typed like a user would: click the field (real pointer), select
        //    all, type, commit with Tab.
        let is_combo = token.observed.role.eq_ignore_ascii_case("combo box");
        let wayland = plan.is_native();
        let background_route = !delivery.is_foreground()
            && !wayland
            && crate::input::real_pointer_input_available()
            && crate::input::real_keyboard_input_available();
        let foreground_route = delivery.is_foreground() && !wayland;
        if !background_route && !foreground_route {
            let detail = format!(
                "{ax_error}; the keyboard fallback needs {}",
                if wayland {
                    "an X11 session"
                } else {
                    "the focus-free real-input route (a writable /dev/uinput), or delivery_mode:\"foreground\""
                }
            );
            let mut structured = json!({
                "code": "set_value_unavailable",
                "detail": detail,
                "effect": "none",
            });
            // Only X11 can run the foreground keyboard fallback.
            if !wayland {
                structured["escalation"] = json!({ "recommended": "foreground", "reason": "click the field and type the value with delivery_mode:\"foreground\"" });
            }
            return ToolResult::error(format!(
                "set_value: element [{idx}] has no accessibility write route and no keyboard \
                 fallback is available: {detail}."
            ))
            .with_structured(structured);
        }
        let keys = |result| {
            crate::interaction::recorded(
                result,
                "set_value",
                &args,
                if is_combo {
                    ActionTransport::LinuxAtSpiAction
                } else if foreground_route {
                    ActionTransport::LinuxXTest
                } else {
                    ActionTransport::LinuxX11MpxUinput
                },
                plan.actual(),
            )
        };
        let value_for_keys = value.clone();
        let target = token.clone();
        let typed = spawn_blocking_bounded(
            "set_value keyboard fallback",
            foreground_budget(value.len()),
            move || -> anyhow::Result<(Option<crate::input::FocusGuardReport>, Option<String>)> {
                let (win, lx, ly) = resolve_element_local_coords(pid, &target, xid_opt)?;
                if is_combo {
                    return pick_from_popup(
                        &cursor_id,
                        pid,
                        &target,
                        (win, lx, ly),
                        &value_for_keys,
                        plan,
                    );
                }
                if foreground_route {
                    let (sx, sy) = window_local_to_screen(win, lx, ly)?;
                    plan.x11(win, crate::input::ForegroundOptions::pointer(), || {
                        crate::input::send_click_xtest_desktop(
                            sx.round() as i32,
                            sy.round() as i32,
                            1,
                            1,
                        )?;
                        std::thread::sleep(std::time::Duration::from_millis(80));
                        crate::input::send_key_xtest("a", &["ctrl"])?;
                        crate::input::send_type_text_xtest(&value_for_keys)?;
                        crate::input::send_key_xtest("Tab", &[])
                    })?;
                    return Ok((None, None));
                }
                let (_, guard) = crate::input::focus_guard::guarded(Some(pid), || {
                    x11_pixel_click(&cursor_id, win, Point::new(lx as i32, ly as i32), 1, 1, &[])?;
                    std::thread::sleep(std::time::Duration::from_millis(80));
                    background_virtual_key(&cursor_id, pid, win, "a", &["ctrl"])?;
                    background_virtual_text(
                        &cursor_id,
                        pid,
                        win,
                        &value_for_keys,
                        crate::input::TypePacing::default(),
                    )?;
                    background_virtual_key(&cursor_id, pid, win, "Tab", &[])?;
                    Ok(())
                })?;
                Ok((guard, None))
            },
        )
        .await;
        match typed {
            Ok(Ok((guard, warning))) => {
                // Let the toolkit commit on focus-out before reading back.
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                let readback =
                    tokio::task::spawn_blocking(move || crate::atspi::read_value_token(&token))
                        .await
                        .ok()
                        .flatten();
                let result = set_value_result(
                    idx,
                    &value,
                    match (is_combo, foreground_route) {
                        (true, true) => "click_select_fg",
                        (true, false) => "click_select_mpx",
                        (false, true) => "click_type_fg",
                        (false, false) => "click_type_mpx",
                    },
                    readback,
                    guard.as_ref(),
                );
                keys(with_cleanup_warning(result, warning))
            }
            Ok(Err(error)) if crate::atspi::native::is_no_such_option(&error) => {
                no_such_option_result(idx, &error)
            }
            Ok(Err(error)) if error.is::<OptionPickSent>() => {
                let path = if foreground_route {
                    "click_select_fg"
                } else {
                    "click_select_mpx"
                };
                let readback = read_back(token).await;
                keys(pick_sent_result(idx, &value, path, readback, &error))
            }
            Ok(Err(error)) => input_error_result(error),
            Err(error) => ToolResult::error(format!("Task error: {error}")),
        }
    }
}

/// `set_value` named an option the combo box or list does not have.
fn no_such_option_result(idx: usize, error: &anyhow::Error) -> ToolResult {
    let detail = error.to_string();
    let detail = detail
        .strip_prefix(crate::atspi::native::NO_SUCH_OPTION)
        .map(|rest| rest.trim_start_matches(':').trim())
        .unwrap_or(&detail)
        .to_owned();
    ToolResult::error(format!(
        "set_value: element [{idx}] has {detail}; nothing was changed."
    ))
    .with_structured(json!({ "code": "option_not_found", "detail": detail, "effect": "none" }))
}

/// How long `set_value` waits for an opened combo box popup to list its
/// options.
const POPUP_OPTIONS_WAIT: std::time::Duration = std::time::Duration::from_millis(1500);

/// Keyboard-fallback `set_value` on a combo box whose options cannot be
/// selected while it is closed: click it open (the real pointer: XTest in
/// the foreground, the session's MPX pointer in the background), activate
/// the option `value` names from the popup, and press Escape if the popup
/// is still open afterwards (an unknown option, or a toolkit that keeps it
/// open), so no popup is left behind. Returns the focus guard report and a
/// warning when the popup could not be closed after the pick.
fn pick_from_popup(
    cursor_id: &str,
    pid: u32,
    token: &crate::atspi::TokenElement,
    (win, lx, ly): (u64, f64, f64),
    value: &str,
    plan: crate::interaction::Admitted,
) -> anyhow::Result<(Option<crate::input::FocusGuardReport>, Option<String>)> {
    let foreground = plan.delivery().is_foreground();
    let close_popup = || -> anyhow::Result<()> {
        if !crate::atspi::options_showing_token(token) {
            return Ok(());
        }
        if foreground {
            // Inside the click's transaction: the target still has the focus.
            crate::input::send_key_xtest("Escape", &[])
        } else {
            background_virtual_key(cursor_id, pid, win, "Escape", &[]).map(|_| ())
        }
    };
    let pick = || {
        pick_listed_option(value, POPUP_OPTIONS_WAIT, || {
            crate::atspi::activate_option_token(token, value)
        })
    };
    let open_and_pick = || pick_then_close(pick, close_popup);
    if foreground {
        // Open, pick and close in one transaction, so the restore runs once
        // the popup is gone instead of closing it before the pick.
        let (sx, sy) = window_local_to_screen(win, lx, ly)?;
        let (warning, _report) =
            plan.x11(win, crate::input::ForegroundOptions::pointer(), || {
                crate::input::send_click_xtest_desktop(sx.round() as i32, sy.round() as i32, 1, 1)?;
                open_and_pick()
            })?;
        return Ok((None, warning));
    }
    let (warning, guard) = crate::input::focus_guard::guarded(Some(pid), || {
        x11_pixel_click(cursor_id, win, Point::new(lx as i32, ly as i32), 1, 1, &[])?;
        open_and_pick()
    })?;
    Ok((guard, warning))
}

/// Pick the option, then close the popup if it is still open. The pick's
/// error wins. A close that fails after a successful pick is a warning, not
/// an error: the option was set, and an error would invite picking again.
fn pick_then_close(
    pick: impl FnOnce() -> anyhow::Result<String>,
    close: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<Option<String>> {
    let picked = pick();
    // Let the toolkit close the popup on activation before checking.
    std::thread::sleep(std::time::Duration::from_millis(150));
    let closed = close();
    picked?;
    Ok(closed.err().map(|error| {
        format!("closing the combo box popup after the pick failed ({error:#}), so it may still be open")
    }))
}

#[cfg(test)]
#[test]
fn a_failed_popup_close_never_turns_a_pick_into_an_error() {
    let closing_fails = || Err(anyhow::anyhow!("virtual keyboard unavailable"));
    let warning =
        pick_then_close(|| Ok("Medium".into()), closing_fails).expect("the option was picked");
    assert!(
        warning.is_some_and(|warning| warning.contains("virtual keyboard unavailable")),
        "a failed close is reported beside the pick"
    );
    assert_eq!(
        pick_then_close(|| Ok("Medium".into()), || Ok(())).unwrap(),
        None
    );
    let failed = pick_then_close(
        || Err(anyhow::anyhow!("no option named Huge")),
        closing_fails,
    );
    assert_eq!(failed.unwrap_err().to_string(), "no option named Huge");
}

/// Retry `activate` until the opened popup answers with its options or
/// `wait` runs out, then pick the option `value` names. A popup whose every
/// read answered and that still lists no options has no option `value`
/// names: the same `no_such_option` refusal as an unknown option. One whose
/// options could not be read stays an error, since a populated popup can be
/// unreadable too.
fn pick_listed_option(
    value: &str,
    wait: std::time::Duration,
    mut activate: impl FnMut() -> anyhow::Result<OptionPick>,
) -> anyhow::Result<String> {
    let deadline = std::time::Instant::now() + wait;
    loop {
        let pick = activate()?;
        let waiting = std::time::Instant::now() < deadline;
        match pick {
            OptionPick::Picked { name } => return Ok(name),
            OptionPick::NoMatch { options } => {
                return Err(crate::atspi::no_such_option(value, &options))
            }
            OptionPick::NoOptions | OptionPick::Unavailable if waiting => {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            OptionPick::NoOptions => return Err(crate::atspi::no_such_option(value, &[])),
            OptionPick::Unavailable => {
                anyhow::bail!("the combo box popup's options could not be read")
            }
        }
    }
}

async fn read_back(token: crate::atspi::TokenElement) -> Option<String> {
    tokio::task::spawn_blocking(move || crate::atspi::read_value_token(&token))
        .await
        .ok()
        .flatten()
}

/// `set_value` result for a combo box pick that was sent but not answered
/// ([`OptionPickSent`]): the option may be set, so it is reported like a
/// write with its readback, never as a failure that invites picking again.
/// Without a matching readback the effect is unknown, not a no-op, and no
/// escalation is offered.
fn pick_sent_result(
    idx: usize,
    value: &str,
    path: &str,
    readback: Option<String>,
    error: &anyhow::Error,
) -> ToolResult {
    let mut result = set_value_result(idx, value, path, readback, None);
    let note = format!("the option pick was sent, but {error}; it may have taken effect");
    if let Some(structured) = result.structured_content.as_mut() {
        if structured["verified"] != true {
            structured["effect"] = json!("unverifiable");
            if let Some(fields) = structured.as_object_mut() {
                fields.remove("escalation");
            }
        }
        structured["note"] = json!(note);
    }
    if let Some(cua_driver_core::protocol::Content::Text { text, .. }) = result.content.first_mut()
    {
        text.push_str(&format!(
            " Note: {note}. Read it back before picking again."
        ));
    }
    result
}

/// `set_value` result with an honest verification: `verified` only when the
/// element read back the requested value.
fn set_value_result(
    idx: usize,
    value: &str,
    path: &str,
    readback: Option<String>,
    guard: Option<&crate::input::FocusGuardReport>,
) -> ToolResult {
    let normalised_path = readback
        .as_deref()
        .is_some_and(|seen| path_normalised_to_basename(value, seen));
    let verified = readback
        .as_deref()
        .is_some_and(|seen| values_agree(value, seen))
        || normalised_path;
    let mut structured = json!({
        "path": path,
        "verified": verified,
        "effect": if verified { "confirmed" } else if readback.is_some() { "suspected_noop" } else { "unverifiable" },
    });
    let mut text = format!("Set [{idx}] to '{value}' (path={path})");
    match readback {
        Some(seen) if normalised_path => {
            structured["readback"] = json!(seen);
            text.push_str(&format!(
                ". File chooser changed directory and kept '{seen}' (committed)."
            ));
        }
        Some(seen) if seen == value => text.push_str(". Readback matched."),
        Some(seen) if verified => text.push_str(&format!(". Read back '{seen}'.")),
        Some(seen) => {
            structured["readback"] = json!(seen);
            structured["escalation"] = non_ax_escalation();
            text.push_str(&format!(
                ". Read back '{seen}'. Commit uncertain. Check get_window_state."
            ));
        }
        None => {
            structured["readback"] = Value::Null;
            text.push_str(". Unconfirmed. Check get_window_state.");
        }
    }
    attach_focus_guard(ToolResult::text(text).with_structured(structured), guard)
}

/// A Qt/GTK file chooser given an absolute path in its "File name" field
/// moves to that directory and shows only the final component: the readback
/// is the basename, and the write committed.
fn path_normalised_to_basename(value: &str, seen: &str) -> bool {
    let value = value.trim();
    let seen = seen.trim();
    value.contains('/')
        && !seen.is_empty()
        && value
            .rsplit('/')
            .next()
            .is_some_and(|base| !base.is_empty() && base == seen)
}

#[cfg(test)]
mod set_value_tests {
    use super::*;

    #[test]
    fn a_file_chooser_keeping_the_basename_counts_as_committed() {
        assert!(path_normalised_to_basename(
            "/home/user/Desktop/tone.wav",
            "tone.wav"
        ));
        assert!(!path_normalised_to_basename(
            "/home/user/Desktop/tone.wav",
            "other.wav"
        ));
        assert!(!path_normalised_to_basename("tone.wav", "tone.wav"));
        let ok = set_value_result(
            3,
            "/home/user/Desktop/tone.wav",
            "ax",
            Some("tone.wav".into()),
            None,
        );
        let s = ok.structured_content.unwrap();
        assert_eq!(s["verified"], true);
        assert_eq!(s["effect"], "confirmed");
    }

    #[test]
    fn readback_agreement_is_numeric_aware() {
        assert!(values_agree("40", "40.0"));
        assert!(values_agree("40", " 40 "));
        assert!(values_agree("abc", "abc"));
        assert!(!values_agree("40", "41"));
        assert!(!values_agree("40", "forty"));
    }

    #[test]
    fn set_value_result_is_verified_only_on_matching_readback() {
        let ok = set_value_result(3, "40", "click_type_mpx", Some("40.0".into()), None);
        let s = ok.structured_content.unwrap();
        assert_eq!(s["verified"], true);
        assert_eq!(s["effect"], "confirmed");
        let noop = set_value_result(3, "40", "ax", Some("10.0".into()), None);
        let s = noop.structured_content.unwrap();
        assert_eq!(s["verified"], false);
        assert_eq!(s["effect"], "suspected_noop");
        assert_eq!(s["readback"], "10.0");
        let blind = set_value_result(3, "40", "ax", None, None);
        assert_eq!(blind.structured_content.unwrap()["effect"], "unverifiable");
    }

    #[test]
    fn a_combo_box_listing_no_options_refuses_the_value_and_changes_nothing() {
        let mut attempts = 0;
        let error = pick_listed_option("Blue", std::time::Duration::ZERO, || {
            attempts += 1;
            Ok(OptionPick::NoOptions)
        })
        .unwrap_err();
        assert_eq!(attempts, 1);
        assert!(crate::atspi::native::is_no_such_option(&error), "{error}");
        let refused = no_such_option_result(3, &error);
        assert_eq!(refused.is_error, Some(true));
        let s = refused.structured_content.unwrap();
        assert_eq!(s["code"], "option_not_found");
        assert_eq!(s["effect"], "none");
        assert_eq!(s["detail"], "no option \"Blue\"; it lists no options");
    }

    #[test]
    fn an_unreadable_popup_is_never_reported_as_having_no_such_option() {
        let error = pick_listed_option("Blue", std::time::Duration::ZERO, || {
            Ok(OptionPick::Unavailable)
        })
        .unwrap_err();
        assert!(!crate::atspi::native::is_no_such_option(&error), "{error}");
    }

    #[test]
    fn a_popup_that_lists_its_options_late_still_gets_the_pick() {
        let mut attempts = 0;
        let picked = pick_listed_option("Blue", std::time::Duration::from_secs(5), || {
            attempts += 1;
            Ok(match attempts {
                1 => OptionPick::Unavailable,
                2 => OptionPick::NoOptions,
                _ => OptionPick::Picked {
                    name: "Blue".to_owned(),
                },
            })
        })
        .unwrap();
        assert_eq!(picked, "Blue");
        assert_eq!(attempts, 3);
    }

    #[test]
    fn a_sent_pick_is_never_reported_as_failed_or_a_noop() {
        let sent = anyhow::Error::new(OptionPickSent("the option's action did not answer".into()));
        // The combo box already shows the option: the pick landed.
        let landed = pick_sent_result(3, "Medium", "ax", Some("Medium".into()), &sent);
        assert_ne!(landed.is_error, Some(true));
        let s = landed.structured_content.unwrap();
        assert_eq!(s["verified"], true);
        assert_eq!(s["effect"], "confirmed");
        // It shows the old option, or nothing: unknown, with no escalation
        // that would send the pick again.
        for readback in [Some("Small".to_owned()), None] {
            let unknown = pick_sent_result(3, "Medium", "click_select_mpx", readback, &sent);
            assert_ne!(unknown.is_error, Some(true));
            let s = unknown.structured_content.unwrap();
            assert_eq!(s["verified"], false);
            assert_eq!(s["effect"], "unverifiable");
            assert!(s.get("escalation").is_none(), "{s}");
            assert!(s["note"]
                .as_str()
                .unwrap()
                .contains("may have taken effect"));
        }
    }

    #[tokio::test]
    async fn guarded_set_value_validates_args_before_prompt_window_enumeration() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use crate::atspi::{snapshot::AtspiSnapshot, AtspiIdentity, AtspiNode};
        use crate::security_prompt::{check_windows_result, SecurityPromptGuardTool};
        use cua_driver_core::{
            element_token::token_for, protocol::Content, security_prompt::SECURITY_PROMPT_PROTECTED,
        };

        fn text(result: &ToolResult) -> &str {
            match result.content.first() {
                Some(Content::Text { text, .. }) => text.as_str(),
                other => panic!("expected text ToolResult, got {other:?}"),
            }
        }

        let state = ToolState::new();
        let wrapped = SecurityPromptGuardTool::new(SetValueTool {
            state: state.clone(),
        })
        .with_arg_validator(SetValueTool::validate_args);
        let window_checks = Arc::new(AtomicUsize::new(0));

        // Missing element_token is rejected without querying the display server.
        let checks = window_checks.clone();
        let missing_token = wrapped
            .invoke_with_checks(
                json!({"pid": 1, "window_id": 1, "value": "0"}),
                |_| None,
                move |args| {
                    checks.fetch_add(1, Ordering::SeqCst);
                    async move { check_windows_result(&args, Err(anyhow::anyhow!("no display"))) }
                },
            )
            .await;
        assert_eq!(missing_token.is_error, Some(true));
        assert_eq!(
            text(&missing_token),
            "set_value requires element_token to address the target element."
        );
        assert_eq!(window_checks.load(Ordering::SeqCst), 0);

        // Non-string/number values are rejected as invalid_arguments without querying windows.
        let checks = window_checks.clone();
        let bad_value = wrapped
            .invoke_with_checks(
                json!({"pid": 1, "window_id": 1, "value": true}),
                |_| None,
                move |args| {
                    checks.fetch_add(1, Ordering::SeqCst);
                    async move { check_windows_result(&args, Err(anyhow::anyhow!("no display"))) }
                },
            )
            .await;
        assert_eq!(bad_value.is_error, Some(true));
        assert_eq!(
            text(&bad_value),
            "set_value: 'value' must be a string or a number."
        );
        assert_eq!(
            bad_value.structured_content.as_ref().unwrap()["code"],
            "invalid_arguments"
        );
        assert_eq!(window_checks.load(Ordering::SeqCst), 0);

        // A call carrying a valid published element_token still hits fail-closed enumeration.
        let payload = AtspiSnapshot::from_nodes(&[AtspiNode {
            element_index: Some(0),
            role: "text".into(),
            name: None,
            value: None,
            checked: None,
            enabled: Some(true),
            selected: None,
            focused: None,
            description: None,
            document_uri: None,
            actions: Vec::new(),
            element_key: 0,
            identity: Some(AtspiIdentity {
                bus_name: ":1.42".into(),
                path: "/field".into(),
                frame_bus_name: ":1.42".into(),
                frame_path: "/frame".into(),
            }),
            depth: 0,
            parent_element_index: None,
            in_web_content: false,
            object_ref: None,
        }]);
        let snapshot_id = state.snapshots.publish(1, 1, payload);
        let checks = window_checks.clone();
        let refused = wrapped
            .invoke_with_checks(
                json!({
                    "pid": 1,
                    "window_id": 1,
                    "element_token": token_for(snapshot_id, 0),
                    "value": "42",
                }),
                |_| None,
                move |args| {
                    checks.fetch_add(1, Ordering::SeqCst);
                    async move { check_windows_result(&args, Err(anyhow::anyhow!("no display"))) }
                },
            )
            .await;
        assert_eq!(refused.is_error, Some(true));
        let structured = refused.structured_content.unwrap();
        assert_eq!(structured["refusal"]["code"], SECURITY_PROMPT_PROTECTED);
        assert_eq!(
            structured["refusal"]["owner"],
            "linux_security_prompt_enumeration_unavailable"
        );
        assert_eq!(window_checks.load(Ordering::SeqCst), 1);
    }
}
