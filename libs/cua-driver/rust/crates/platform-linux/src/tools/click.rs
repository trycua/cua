// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use async_trait::async_trait;
use cua_driver_contract::ClickButton;
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef},
    tool_args::{parse_legacy_click_input, ArgsExt as _},
};
use serde_json::{json, Value};
use std::sync::Arc;

use crate::routes::LinuxPointer as _;

use super::impl_::{
    apply_foreground_report, atspi_click_outcome_unknown, atspi_outcome_unknown,
    attach_focus_guard, capture_admission_error, checked_element_local_coords,
    coordinate_frame_schema, desktop_click_awaits_cursor_arrival, desktop_frame_requested,
    desktop_frame_unmapped, desktop_input_space, desktop_to_window_local, element_is_menu_role,
    element_needs_real_click, element_screen_center, emit_cursor_hook, foreground_budget,
    foreground_hyprland_action, foreground_hyprland_refusal, foreground_structured,
    hyprland_foreground, input_error_result, isolated_hyprland_action,
    isolated_hyprland_background, isolated_hyprland_refusal, isolated_hyprland_result,
    isolated_hyprland_task_error, keys_refused_for_focused_app_while_action_runs,
    keys_refused_while_action_runs, named_session_cursor_key, non_ax_escalation,
    note_action_still_running, parse_mouse_button, prepare_desktop_click_cursor,
    prove_token_element, push_evidence, refuse_if_disabled, require_point_args, resolve_cursor_key,
    resolve_element_local_coords, reveal_pointer_action_for, reveal_pointer_action_target_for,
    screenshot_scale, spawn_blocking_bounded, spawn_isolated_hyprland,
    synthetic_pointer_is_dropped, unavailable_chromium_background,
    unavailable_wayland_focused_input_background, window_local_to_screen,
    window_scope_unproven_refusal, with_pixel_points, x11_background_click,
    x11_pixel_click_no_focus_steal, AimedPoint, CoordinateContext, PointerRoute, ToolState,
};

#[cfg(test)]
use super::impl_::{stale_observed_element, token_element_for};

/// A snapshot frame `(x, y, w, h)` as the overlay target rect, only when it
/// is non-empty and actually contains the glide point (a redirected press or
/// a frame in another space gets no rect rather than a wrong one).
fn frame_target_rect(bounds: Option<(i32, i32, u32, u32)>, sx: f64, sy: f64) -> Option<[f64; 4]> {
    let (x, y, w, h) = bounds?;
    let rect = [f64::from(x), f64::from(y), f64::from(w), f64::from(h)];
    (w > 0
        && h > 0
        && sx >= rect[0]
        && sy >= rect[1]
        && sx <= rect[0] + rect[2]
        && sy <= rect[1] + rect[3])
        .then_some(rect)
}

/// The cursor glides to an element before its click. A failed lookup skips
/// only the glide, except a window-membership failure, which refuses.
fn element_click_placement(
    placement: anyhow::Result<(u64, f64, f64)>,
    xid: Option<u64>,
) -> Result<Option<(u64, f64, f64)>, ToolResult> {
    match placement {
        Ok(point) => Ok(Some(point)),
        Err(error) if crate::atspi::is_window_membership_unproven(&error) => Err(
            window_scope_unproven_refusal("click", xid.unwrap_or(0), &error.to_string()),
        ),
        Err(_) => Ok(None),
    }
}

async fn reveal_element_click_placement(
    state: &ToolState,
    cursor_id: &str,
    placement: Option<(u64, f64, f64)>,
    observed_bounds: Option<(i32, i32, u32, u32)>,
) {
    let Some((xid, sx, sy)) = placement else {
        return;
    };
    if xid != 0 {
        crate::overlay::send_command_for(
            cursor_id.to_owned(),
            cursor_overlay::OverlayCommand::PinAbove(xid),
        );
    }
    reveal_pointer_action_target_for(
        state,
        cursor_id,
        sx,
        sy,
        true,
        frame_target_rect(observed_bounds, sx, sy),
    )
    .await;
}

#[cfg(test)]
mod token_window_scope_tests {
    use super::{element_click_placement, stale_observed_element, token_element_for};
    use crate::atspi::native::{window_element_membership, ObjectRef};
    use crate::atspi::snapshot::{cached_element, forget_window, update_snapshot, CachedElement};
    use crate::atspi::{AtspiIdentity, AtspiNode, Snapshots, TokenElement, WindowProof};
    use cua_driver_core::element_token::{token_for, ResolvedElement};
    use cua_driver_core::protocol::ToolResult;

    // One process owns windows A and B; each has a text field at the same index.
    const PID: u32 = 515_151;
    const WINDOW_A: u64 = 1;
    const WINDOW_B: u64 = 2;
    const INDEX: usize = 3;

    fn identity(path: &str) -> AtspiIdentity {
        AtspiIdentity {
            bus_name: ":1.42".into(),
            path: path.into(),
            frame_bus_name: ":1.42".into(),
            frame_path: "/frame".into(),
        }
    }

    fn object_ref(path: &str) -> Option<ObjectRef> {
        Some(ObjectRef {
            bus: ":1.42".into(),
            path: path.into(),
        })
    }

    fn observed(path: &str) -> CachedElement {
        CachedElement {
            key: 0,
            identity: identity(path),
            object_ref: object_ref(path),
            role: "text".into(),
            disabled: false,
            in_web_content: false,
            bounds: None,
        }
    }

    fn text_field(path: &str) -> AtspiNode {
        AtspiNode {
            element_index: Some(INDEX),
            role: "text".into(),
            name: None,
            value: None,
            checked: None,
            expanded: None,
            enabled: Some(true),
            selected: None,
            focused: None,
            description: None,
            document_uri: None,
            actions: Vec::new(),
            element_key: 0,
            identity: Some(identity(path)),
            depth: 0,
            parent_element_index: None,
            in_web_content: false,
            object_ref: object_ref(path),
        }
    }

    fn refusal_code(refusal: &ToolResult) -> &str {
        assert_eq!(refusal.is_error, Some(true));
        let structured = refusal.structured_content.as_ref().expect("structured");
        assert_eq!(structured["status"], "refused");
        structured["refusal"]["code"]
            .as_str()
            .expect("refusal code")
    }

    #[test]
    fn an_unproven_window_element_refuses_before_dispatch() {
        // The membership walk no longer finds the element in window 2's scope.
        let proven = |membership: anyhow::Result<()>| membership.map(|()| WindowProof::Proven);
        let unproven = proven(window_element_membership(Some(0), None, || false));
        let refusal =
            token_element_for("click", 2, 3, observed("/a"), unproven).expect_err("refused");
        assert_eq!(refusal_code(&refusal), "window_scope_unproven");
        let gone = proven(window_element_membership(None, Some(0), || true));
        let refusal =
            token_element_for("type_text", 2, 3, observed("/a"), gone).expect_err("refused");
        assert_eq!(refusal_code(&refusal), "window_scope_unproven");
        assert!(token_element_for("click", 2, 3, observed("/a"), Ok(WindowProof::Proven)).is_ok());
    }

    #[test]
    fn a_membership_failure_in_the_click_glide_refuses_instead_of_acting() {
        let unproven = window_element_membership(Some(0), None, || false).map(|()| (2, 0.0, 0.0));
        let refusal = element_click_placement(unproven, Some(2)).expect_err("refused");
        assert_eq!(refusal_code(&refusal), "window_scope_unproven");
        // Any other lookup failure only skips the cursor glide.
        let other = element_click_placement(
            Err(anyhow::anyhow!("element exposes no Component interface")),
            Some(2),
        );
        assert!(matches!(other, Ok(None)));
        assert!(matches!(
            element_click_placement(Ok((2, 10.0, 20.0)), Some(2)),
            Ok(Some((2, x, y))) if x == 10.0 && y == 20.0
        ));
    }

    #[test]
    fn a_proven_token_dispatches_to_its_own_element_while_another_window_is_retained() {
        // Both windows' snapshots are retained: in the runtime store and in the
        // (pid, window) side index.
        let snapshots = Snapshots::new();
        let tokens =
            [(WINDOW_A, "/window_a/text"), (WINDOW_B, "/window_b/text")].map(|(window, path)| {
                let payload = update_snapshot(PID, window, &[text_field(path)], &[]);
                (snapshots.publish(PID as i32, window, payload), window, path)
            });
        let mut pid_only = Vec::new();
        for (snapshot, window, path) in tokens {
            let args = serde_json::json!({ "element_token": token_for(snapshot, INDEX) });
            let Ok(ResolvedElement::Element {
                window_id,
                element_index,
                element,
            }) = snapshots.resolve(PID as i32, &args)
            else {
                panic!("the token for window {window} resolves to its element");
            };
            assert_eq!(window_id, window);
            // The fresh walk scoped to the window finds the observed identity.
            let proof =
                window_element_membership(Some(0), Some(0), || true).map(|()| WindowProof::Proven);
            let token = token_element_for("type_text", window_id, element_index, element, proof)
                .expect("membership proven");
            // Text, focus, value and scroll dispatch address this object.
            assert_eq!(token.object().expect("addressable").path, path);
            assert!(!token.may_reresolve, "a proven token never re-resolves");
            pid_only.push(cached_element(PID, None, INDEX).and_then(|element| element.object_ref));
        }
        // The PID-only lookup the earlier dispatch used gives both tokens the same
        // window's element, so it acted on the wrong window for one of them.
        assert_eq!(pid_only[0], pid_only[1]);
        forget_window(PID, WINDOW_A);
        forget_window(PID, WINDOW_B);
    }

    #[test]
    fn a_gone_observed_object_refuses_as_a_stale_token() {
        let mut gone = observed("/window_b/text");
        gone.object_ref = None;
        let token = TokenElement::new(INDEX, gone, WindowProof::Proven);
        let error = token.object().expect_err("no D-Bus address");
        let refusal = stale_observed_element("type_text", INDEX, &error).expect("stale");
        assert_eq!(
            refusal.structured_content.expect("structured")["code"],
            "stale_element_token"
        );
        // A write the toolkit rejected is not a stale token.
        let rejected = anyhow::anyhow!("EditableText write was rejected");
        assert!(stale_observed_element("type_text", INDEX, &rejected).is_none());
    }
}

#[cfg(test)]
mod element_click_cursor_tests {
    use super::super::cursor_tools::GetAgentCursorStateV2Tool;
    use super::{
        element_click_placement, element_screen_center, frame_target_rect,
        reveal_element_click_placement, ToolState,
    };
    use crate::atspi::snapshot::CachedElement;
    use crate::atspi::{AtspiIdentity, TokenElement, WindowProof};
    use cua_driver_core::agent_cursor::{set_input_origin, InputOrigin};
    use cua_driver_core::cursor_hook::{set_cursor_hook_fn, CursorHookEvent};
    use cua_driver_core::tool::Tool;
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    fn token_with_bounds(bounds: Option<(i32, i32, u32, u32)>) -> TokenElement {
        TokenElement::new(
            10,
            CachedElement {
                key: 10,
                identity: AtspiIdentity {
                    bus_name: ":1.42".into(),
                    path: "/button/9".into(),
                    frame_bus_name: ":1.42".into(),
                    frame_path: "/frame".into(),
                },
                object_ref: None,
                role: "button".into(),
                disabled: false,
                in_web_content: false,
                bounds,
            },
            WindowProof::Proven,
        )
    }

    #[tokio::test]
    async fn element_click_placement_updates_cursor_and_skips_empty_bounds() {
        const CHILD: &str = "CUA_TEST_CLICK_ELEMENT_CURSOR";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tools::click::element_click_cursor_tests::element_click_placement_updates_cursor_and_skips_empty_bounds",
                ])
                .env(CHILD, "1")
                .env_remove("WAYLAND_DISPLAY")
                .env_remove(crate::desktop::ENABLE_WAYLAND_ENV)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            assert!(
                String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{output:?}"
            );
            return;
        }

        let events: Arc<Mutex<Vec<CursorHookEvent>>> = Arc::default();
        let sink = events.clone();
        assert!(
            set_cursor_hook_fn(move |event| sink.lock().unwrap().push(event)),
            "isolated child process owns the cursor hook"
        );

        let _overlay_host = crate::overlay::install_test_live_x11_host();
        let state = ToolState::new_with_overlay(true);
        let state_tool = GetAgentCursorStateV2Tool {
            state: state.clone(),
        };
        let session = "probe1";

        // Valid cached bounds move the session cursor to the element center and
        // emit both the move and click-pulse hook events (matching coordinate clicks).
        let valid = token_with_bounds(Some((1528, 714, 102, 44)));
        let center = element_screen_center(42, &valid, Some(7)).expect("valid bounds center");
        assert_eq!(center, (1579.0, 736.0));
        assert_eq!(
            frame_target_rect(valid.observed.bounds, center.0, center.1),
            Some([1528.0, 714.0, 102.0, 44.0])
        );
        let placement = element_click_placement(Ok((7, center.0, center.1)), Some(7))
            .expect("valid placement does not refuse");
        reveal_element_click_placement(&state, session, placement, valid.observed.bounds).await;

        let report = state_tool.invoke(json!({ "session": session })).await;
        assert_ne!(report.is_error, Some(true), "{report:?}");
        assert_eq!(
            report.structured_content.as_ref().unwrap()["position"],
            json!({ "x": 1579.0, "y": 736.0 })
        );
        {
            let recorded = events.lock().unwrap();
            assert_eq!(recorded.len(), 2);
            assert_eq!(
                (
                    recorded[0].cursor_id.as_str(),
                    recorded[0].x,
                    recorded[0].y,
                    recorded[0].pressed
                ),
                (session, 1579.0, 736.0, false)
            );
            assert_eq!(
                (
                    recorded[1].cursor_id.as_str(),
                    recorded[1].x,
                    recorded[1].y,
                    recorded[1].pressed
                ),
                (session, 1579.0, 736.0, true)
            );
        }

        // Disable the cursor, then act on missing or zero-sized bounds: placement
        // skips cleanly without refusing, moving the cursor, reviving it, or
        // emitting cursor hook events.
        state.cursor_registry.set_enabled(session, false);
        for empty in [None, Some((1300, 160, 0, 44)), Some((1300, 160, 102, 0))] {
            let token = token_with_bounds(empty);
            let center_res = element_screen_center(42, &token, Some(7)).map(|(cx, cy)| (7, cx, cy));
            let placement = element_click_placement(center_res, Some(7))
                .expect("missing or empty bounds must not refuse the click");
            assert_eq!(placement, None, "{empty:?}");
            reveal_element_click_placement(&state, session, placement, token.observed.bounds).await;
        }
        let after_empty = state.cursor_registry.get(session).expect("session cursor");
        assert_eq!(after_empty.x.zip(after_empty.y), Some((1579.0, 736.0)));
        assert!(!after_empty.config.enabled);
        assert_eq!(events.lock().unwrap().len(), 2);

        // Linux input intentionally revives a disabled cursor once valid bounds exist.
        let sibling = token_with_bounds(Some((1312, 714, 102, 44)));
        let (sx, sy) = element_screen_center(42, &sibling, Some(7)).expect("sibling center");
        reveal_element_click_placement(&state, session, Some((7, sx, sy)), sibling.observed.bounds)
            .await;
        let revived = state.cursor_registry.get(session).expect("session cursor");
        assert!(revived.config.enabled);
        assert_eq!(revived.x.zip(revived.y), Some((1363.0, 736.0)));

        // Human-origin sessions remain suppressed from overlay rendering.
        set_input_origin("human-probe", InputOrigin::Human);
        assert!(!crate::overlay::draws_cursor("human-probe"));
        set_input_origin("human-probe", InputOrigin::Agent);
    }
}

/// `scope:"desktop"` alongside a pid/window target: the caller read `x,y` off
/// `get_desktop_state` (screen pixels) but still names the window to act on.
/// Upper bound for one AT-SPI element operation (bounds lookup / action).
/// The AT-SPI layer bounds single bus calls, but a full tree walk over a large
/// GTK/VCL window chains many of them; observed stalls ran to minutes.
const ELEMENT_AX_BUDGET: std::time::Duration = std::time::Duration::from_secs(30);

/// After a pointer press: name the grid cell that holds the widget focus now
/// (LibreOffice reports "D2"), so a one-row miss shows in the click result
/// instead of after six typed values. Read from the focus-event log only,
/// so it costs nothing when the press did not land on a grid.
async fn attach_focused_cell(mut result: ToolResult, pid: u32) -> ToolResult {
    if result.is_error == Some(true) {
        return result;
    }
    let focused = tokio::task::spawn_blocking(move || crate::atspi::focused_control(pid))
        .await
        .ok()
        .flatten();
    let Some((role, name)) = focused.filter(|(role, name)| {
        let role = role.to_ascii_lowercase();
        (role.contains("cell") || role == "table cell") && !name.trim().is_empty()
    }) else {
        return result;
    };
    result
        .content
        .push(cua_driver_core::protocol::Content::text(format!(
            "focus: cell {name}"
        )));
    let mut structured = result
        .structured_content
        .take()
        .unwrap_or_else(|| json!({}));
    structured["focused_cell"] = json!(name);
    push_evidence(
        &mut structured,
        json!({
            "kind": "native_api_result",
            "detail": format!("the accessible holding the focus after the press is {role} \"{name}\""),
        }),
    );
    result.structured_content = Some(structured);
    result
}

fn coordinate_click_context(
    native_refusal: Option<ToolResult>,
    resolve_context: impl FnOnce() -> Result<CoordinateContext, ToolResult>,
) -> Result<CoordinateContext, ToolResult> {
    if let Some(refusal) = native_refusal {
        return Err(refusal);
    }
    resolve_context()
}

fn element_click_prefers_ax(
    hyprland_foreground: bool,
    button: u8,
    count: usize,
    has_modifiers: bool,
) -> bool {
    !has_modifiers && (!hyprland_foreground || (button == 1 && count == 1))
}

/// Whether a background element AT-SPI click runs under the X11 focus guard.
/// Native Wayland sessions do not expose focus over X11, matching `invoke_menu`
/// and `launch_app`.
fn element_ax_guard_pid(foreground: bool, wayland: bool, pid: u32) -> Option<u32> {
    (!foreground && !wayland).then_some(pid)
}

/// The token click's AT-SPI action did not finish within [`ELEMENT_AX_BUDGET`].
/// It may still land, so the result carries no escalation: `run_steps` must
/// not send it again before the caller has looked.
fn element_ax_timeout(idx: usize) -> ToolResult {
    ToolResult::error(format!(
        "click: the AT-SPI action for element [{idx}] did not complete within \
         {ELEMENT_AX_BUDGET:?}; its effect is unknown. Take a screenshot; only if the \
         click did not land, retry by pixel (x/y) or with delivery_mode:\"foreground\"."
    ))
    .with_structured(json!({
        "code": "ax_timeout",
        "effect": "unknown",
    }))
}

fn foreground_ax_click_unknown(pid: u32, idx: usize) -> ToolResult {
    atspi_outcome_unknown(
        format!(
            "click: AT-SPI activation outcome is unknown for element [{idx}] (pid {pid}); refresh state before another action."
        ),
        cua_driver_core::action_record::ActionTransport::LinuxAtSpiAction,
        crate::input::delivery::DeliveryMode::Foreground,
        None,
    )
}

#[cfg(test)]
#[test]
fn element_ax_guard_skips_native_wayland_and_foreground() {
    assert_eq!(element_ax_guard_pid(false, true, 42), None);
    assert_eq!(element_ax_guard_pid(true, true, 42), None);
    assert_eq!(element_ax_guard_pid(true, false, 42), None);
    assert_eq!(element_ax_guard_pid(false, false, 42), Some(42));
}

#[cfg(test)]
#[tokio::test]
async fn recoverable_element_ax_miss_preserves_dispatch_deadline() {
    use cua_driver_core::desktop_state::{request, Dispatch, Mode, Window, Worker};
    use std::time::{Duration, Instant};

    const CHILD: &str = "CUA_TEST_CLICK_RECOVERABLE_AX";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tools::click::recoverable_element_ax_miss_preserves_dispatch_deadline",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{output:?}"
        );
        return;
    }

    request(async {
        let target = Window { pid: 42, id: 7 };
        let prior = Window { pid: 99, id: 11 };
        cua_driver_core::desktop_state::spawn_blocking(move || {
            let worker = Worker::begin(target, prior, Mode::Background, |_| Ok(())).unwrap();
            worker.validate(|| Ok(())).unwrap();
            let inner = worker
                .run(|| Ok(Err::<(), _>(anyhow::anyhow!("no safe activation action"))))
                .expect("recoverable miss must not fail the guarded worker");
            assert!(inner.is_err());
        })
        .await
        .unwrap();

        assert!(Dispatch::current().check().is_ok());
        spawn_blocking_bounded("element click", Duration::from_secs(3), move || {
            assert!(
                crate::interaction::operation_deadline(Duration::from_secs(3))
                    > Instant::now() + Duration::from_secs(2)
            );
            let fallback = Worker::begin(target, prior, Mode::Background, |_| Ok(()))?;
            fallback.validate(|| Ok(()))?;
            fallback.run(|| Ok(()))
        })
        .await
        .unwrap()
        .unwrap();

        Dispatch::current().interrupt("test cleanup");
        assert!(crate::interaction::operation_deadline(Duration::from_secs(3)) <= Instant::now());
        let detached = tokio::task::spawn_blocking(|| {
            crate::interaction::operation_deadline(Duration::from_secs(3))
        })
        .await
        .unwrap();
        assert!(detached > Instant::now() + Duration::from_secs(2));
    })
    .await
    .unwrap();
}

#[cfg(test)]
#[test]
fn foreground_ax_click_error_does_not_claim_delivery_or_request_replay() {
    let result = foreground_ax_click_unknown(123, 4);
    assert_eq!(result.is_error, Some(true));
    let wire = serde_json::to_value(&result).unwrap();
    assert_eq!(wire["isError"], true);
    let public = &wire["structuredContent"];
    assert_eq!(
        *public,
        serde_json::to_value(result.action_record.unwrap().public_result().unwrap()).unwrap()
    );
    assert_eq!(public["effect"], "unverifiable");
    assert_eq!(public["route"], "accessibility");
    assert_eq!(public["delivery"]["mode"], "unknown");
    assert!(public.get("escalation").is_none());
    assert!(public["delivery"].get("delivered_count").is_none());
}

#[cfg(test)]
#[test]
fn atspi_input_that_may_have_landed_is_reported_without_a_retry_hint() {
    use super::impl_::atspi_text_outcome_unknown;
    use super::invoke_menu::menu_command_outcome_unknown;
    use crate::input::delivery::DeliveryMode;
    let sent = anyhow::Error::new(crate::atspi::InputMayHaveLanded(
        "EditableText.InsertText did not answer in time".into(),
    ));
    for (result, route) in [
        (
            atspi_text_outcome_unknown(DeliveryMode::BackgroundPreferred, &sent),
            "accessibility",
        ),
        (
            atspi_click_outcome_unknown(
                "the point (4.0, 5.0)",
                DeliveryMode::BackgroundPreferred,
                &sent,
            ),
            "accessibility",
        ),
        (
            menu_command_outcome_unknown(DeliveryMode::BackgroundPreferred, &sent),
            "accessibility",
        ),
        (element_ax_timeout(3), ""),
    ] {
        assert_eq!(result.is_error, Some(true));
        let wire = serde_json::to_value(&result).unwrap();
        let structured = &wire["structuredContent"];
        // Neither the code, a refusal nor an escalation invites a second
        // delivery.
        assert_ne!(structured["code"], "background_unavailable", "{structured}");
        assert!(structured.get("refusal").is_none(), "{structured}");
        assert!(structured.get("escalation").is_none(), "{structured}");
        assert!(structured.get("suggestion").is_none(), "{structured}");
        let text = wire["content"][0]["text"].as_str().unwrap();
        assert!(
            !text.contains("Retry this action with delivery_mode"),
            "{text}"
        );
        if route.is_empty() {
            assert_eq!(structured["effect"], "unknown");
            continue;
        }
        // The public action contract: effect unknown to the driver, delivery
        // happened in an unknown way, no delivered count claimed.
        assert_eq!(structured["effect"], "unverifiable");
        assert_eq!(structured["route"], route);
        assert_eq!(structured["delivery"], json!({"mode": "unknown"}));
        let record = result.action_record.unwrap();
        assert_eq!(
            record.requested_delivery,
            cua_driver_core::action_record::RequestedDelivery::Background
        );
        assert_eq!(
            *structured,
            serde_json::to_value(record.public_result().unwrap()).unwrap()
        );
    }
}

#[cfg(test)]
#[test]
fn hyprland_foreground_semantic_click_preserves_pointer_gestures() {
    assert!(element_click_prefers_ax(true, 1, 1, false));
    for (button, count) in [(2, 1), (3, 1), (1, 0), (1, 2), (1, 3), (2, 2), (3, 3)] {
        assert!(!element_click_prefers_ax(true, button, count, false));
    }
    // Preserve the existing AT-SPI eligibility for all other delivery routes.
    for button in [1, 2, 3] {
        for count in [0, 1, 2, 3] {
            assert!(element_click_prefers_ax(false, button, count, false));
            assert!(!element_click_prefers_ax(false, button, count, true));
            assert!(!element_click_prefers_ax(true, button, count, true));
        }
    }
}

#[cfg(test)]
#[test]
fn coordinate_click_keeps_wayland_background_refusal_ahead_of_screenshot_context() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let resolved = AtomicBool::new(false);
    let native_refusal = crate::input::delivery::background_unavailable_error(
        crate::input::delivery::BackgroundUnavailable::FocusedInputOnly,
    );
    let result = coordinate_click_context(Some(native_refusal), || {
        resolved.store(true, Ordering::SeqCst);
        Ok(CoordinateContext::Screenshot(7.35))
    })
    .expect_err("unsupported Wayland background delivery must refuse");

    assert_eq!(
        result.structured_content.as_ref().unwrap()["code"],
        "background_unavailable"
    );
    assert!(
        !resolved.load(Ordering::SeqCst),
        "snapshot context must not be consulted before the native refusal"
    );
}

// ── click ─────────────────────────────────────────────────────────────────────

pub struct ClickTool {
    pub(crate) state: Arc<ToolState>,
}

static CLICK_DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

/// Presses in one click train: 1 to 3, as the contract states. A niri click
/// train is one gated action, so a larger count would mean seconds of
/// presses no recheck covers.
fn click_train(requested: u64) -> usize {
    requested.clamp(1, 3) as usize
}

#[cfg(test)]
#[test]
fn click_trains_stop_at_the_advertised_triple_click() {
    // A niri click train is rechecked once, before its first press, so a
    // `count: 20` must not become seconds of ungated presses.
    let tool = ClickTool {
        state: ToolState::new(),
    };
    let count = &tool.def().input_schema["properties"]["count"];
    assert_eq!(
        (count["minimum"].as_u64(), count["maximum"].as_u64()),
        (Some(1), Some(3))
    );
    assert_eq!(click_train(20), 3);
    assert_eq!(click_train(2), 2);
}

/// Where a foreground element click may put the real pointer.
enum ForegroundElementPlacement {
    /// The element centre lies inside the target window (or a popup of the
    /// same process): XTest-click it there.
    Point { xid: u64, sx: f64, sy: f64 },
    /// The element has no usable on-screen bounds (its menu is closed, its
    /// page is unmapped, its centre is outside every window of the process):
    /// only the AT-SPI action can reach it.
    NoPoint { reason: String },
}

fn parse_desktop_click_args(
    args: &Value,
) -> Result<(cua_driver_contract::LegacyClickInput, usize), ToolResult> {
    if args.get("scope").and_then(Value::as_str) != Some("desktop") {
        return Err(ToolResult::error(
            "click: x,y given with no pid/window_id requires scope=\"desktop\"; \
             use get_desktop_state to read true screen pixels first."
                .to_string(),
        )
        .with_structured(json!({
            "code": "desktop_coordinate_scope_required",
            "suggestion": "pass scope=desktop",
        })));
    }
    let input = parse_legacy_click_input(args)?;
    let n = input.count.unwrap_or(1);
    if n == 0 {
        return Err(ToolResult::error("click.count must be at least 1.")
            .with_structured(json!({ "code": "invalid_arguments" })));
    }
    Ok((input, click_train(u64::from(n))))
}

fn parse_window_click_button(args: &Value) -> Result<u8, ToolResult> {
    // Surface 5: reject unknown buttons so a typo can't silently fall through
    // to a left-click. Empty string keeps back-compat with old clients.
    let button_str_raw = args.str_or("button", "left").to_lowercase();
    if !matches!(button_str_raw.as_str(), "" | "left" | "right" | "middle") {
        return Err(ToolResult::error(format!(
            "click: unknown button \"{button_str_raw}\" — expected one of left, right, middle."
        )));
    }
    let button_str = if button_str_raw.is_empty() {
        "left"
    } else {
        button_str_raw.as_str()
    };
    Ok(parse_mouse_button(button_str))
}

impl ClickTool {
    pub(super) fn validate_args(&self, args: &Value) -> Result<(), ToolResult> {
        let has_pid = args.get("pid").is_some_and(|v| !v.is_null());
        let has_window_id = args.get("window_id").is_some_and(|v| !v.is_null());
        let has_xy = args.get("x").is_some_and(Value::is_number)
            && args.get("y").is_some_and(Value::is_number);
        if args.get("capture_id").is_some() && !has_xy {
            return Err(
                ToolResult::error("click.capture_id requires both x and y coordinates.")
                    .with_structured(json!({ "code": "invalid_arguments" })),
            );
        }
        if has_xy && !has_pid && !has_window_id {
            parse_desktop_click_args(args)?;
            return Ok(());
        }
        let pid = args.require_u32("pid")?;
        parse_window_click_button(args)?;
        self.state.snapshots.resolve(pid as i32, args)?;
        Ok(())
    }
    /// X11 foreground element click. Behave like a user when the element is
    /// really on screen: activate the window and XTest-click the element's
    /// centre. A degenerate centre — the walk answering (0,0) for a menu item
    /// whose menu is closed used to glide the real pointer into the GNOME hot
    /// corner — is never clicked; the observed object's AT-SPI action is fired
    /// instead (`path: "ax_fg"`, a label the core's action record maps to
    /// the AT-SPI transport), with the foreground activation kept, and when
    /// that is not possible either the call is refused
    /// (`element_bounds_unavailable`).
    #[allow(clippy::too_many_arguments)]
    async fn foreground_element_click(
        &self,
        cursor_id: &str,
        pid: u32,
        idx: usize,
        observed: &crate::atspi::snapshot::CachedElement,
        xid_hint: Option<u64>,
        placement: Option<(u64, f64, f64)>,
        button: u8,
        count: usize,
        modifiers: &[String],
    ) -> ToolResult {
        let observed_for_state = observed.clone();
        let decided = tokio::task::spawn_blocking(move || {
            decide_foreground_element_placement(pid, &observed_for_state, xid_hint, placement)
        })
        .await;
        let (xid, decision) = match decided {
            Ok(v) => v,
            Err(e) => return ToolResult::error(format!("Task error: {e}")),
        };
        match decision {
            ForegroundElementPlacement::Point { xid, sx, sy } => {
                // Ask the toolkit who actually owns this screen point before
                // pressing it: a snapshot frame is where the toolkit *said*
                // the element is, and a hidden sibling view (a QFileDialog's
                // off-page QListView mirroring the visible QTreeView) can
                // report a frame nothing is drawn at. See atspi::native::hit_test.
                // Web content is exempt: Chromium's GetAccessibleAtPoint
                // answers with an unrelated `panel` for web elements, so it
                // cannot vouch for (or against) the point.
                let owned_ref = observed
                    .object_ref
                    .clone()
                    .filter(|_| !observed.in_web_content);
                let (sx, sy, redirect_note) = if let Some(oref) = owned_ref {
                    let (pid_c, oref_c, sx_i, sy_i) =
                        (pid, oref, sx.round() as i32, sy.round() as i32);
                    let ownership = tokio::task::spawn_blocking(move || {
                        crate::atspi::native::hit_test::point_ownership(
                            pid_c, xid, &oref_c, sx_i, sy_i,
                        )
                    })
                    .await
                    .unwrap_or(crate::atspi::native::hit_test::PointOwnership::Unknown);
                    match ownership {
                        crate::atspi::native::hit_test::PointOwnership::Redirect {
                            target,
                            screen_point,
                            ..
                        } => (
                            screen_point.0 as f64,
                            screen_point.1 as f64,
                            Some(format!("redirected the press to {}", target.describe())),
                        ),
                        crate::atspi::native::hit_test::PointOwnership::Mismatch { owner } => {
                            return ToolResult::error(format!(
                                "click: element [{idx}] (pid {pid}) has a snapshot frame at \
                                 ({sx_i}, {sy_i}), but that screen point is owned by {}. No click was sent. \
                                 Inspect the obstruction before retrying. Avoid guessing at another \
                                 pixel on the covered control.",
                                owner.describe()
                            ))
                            .with_structured(json!({
                                "code": "element_bounds_unavailable",
                                "effect": "none",
                                "element_index": idx,
                                "reason": "point_owned_by_another_element",
                                "owner": owner.describe(),
                            }));
                        }
                        _ => (sx, sy, None),
                    }
                } else {
                    (sx, sy, None)
                };
                crate::overlay::send_command_for(
                    cursor_id.to_owned(),
                    cursor_overlay::OverlayCommand::PinAbove(xid),
                );
                // A redirected press targets another control: no rect.
                let target_rect = redirect_note
                    .is_none()
                    .then(|| frame_target_rect(observed.bounds, sx, sy))
                    .flatten();
                reveal_pointer_action_target_for(&self.state, cursor_id, sx, sy, true, target_rect)
                    .await;
                let modifier_owned = modifiers.to_vec();
                let result = spawn_blocking_bounded(
                    "foreground element click",
                    foreground_budget(0),
                    move || {
                        let modifier_refs: Vec<&str> =
                            modifier_owned.iter().map(String::as_str).collect();
                        crate::interaction::with_x11_foreground(
                            xid,
                            crate::input::ForegroundOptions::pointer(),
                            crate::interaction::session_policy().click,
                            || {
                                crate::input::send_click_xtest_desktop_with_modifiers(
                                    sx.round() as i32,
                                    sy.round() as i32,
                                    button,
                                    count,
                                    &modifier_refs,
                                )
                            },
                        )
                    },
                )
                .await;
                let window_point = crate::x11::window_info(xid)
                    .map(|w| (sx.round() as i32 - w.x, sy.round() as i32 - w.y))
                    .unwrap_or((sx.round() as i32, sy.round() as i32));
                match result {
                    Ok(Ok(((), report))) => {
                        let confirmed = report.window_change_confirms();
                        let result = ToolResult::text(format!(
                            "Pointer click on [{idx}] (pid {pid}) \
                             (delivery_mode=foreground, focus_after={}){}{}{}",
                            report.focus_after.as_str(),
                            if confirmed {
                                format!("; {}.", report.window_change.as_deref().unwrap_or(""))
                            } else {
                                "; unconfirmed. Check the image.".to_owned()
                            },
                            redirect_note
                                .as_deref()
                                .map(|n| format!(" ({n})."))
                                .unwrap_or_default(),
                            report.focus_note(),
                        ))
                        .with_structured(foreground_structured(
                            "x11_xtest_fg",
                            report,
                            serde_json::Map::new(),
                        ));
                        with_pixel_points(
                            result,
                            Some((sx.round() as i32, sy.round() as i32)),
                            window_point,
                        )
                    }
                    Ok(Err(e)) => input_error_result(e),
                    Err(e) => ToolResult::error(format!("Task error: {e}")),
                }
            }
            ForegroundElementPlacement::NoPoint { reason } => {
                let Some(xid) = xid else {
                    return ToolResult::error(format!(
                        "click: element [{idx}] (pid {pid}) has no usable on-screen bounds \
                         ({reason}) and pid {pid} has no window to activate; no input was sent."
                    ))
                    .with_structured(json!({
                        "code": "element_bounds_unavailable",
                        "effect": "none",
                        "element_index": idx,
                        "reason": reason,
                    }));
                };
                if observed.object_ref.is_none()
                    || button != 1
                    || count != 1
                    || !modifiers.is_empty()
                {
                    return ToolResult::error(format!(
                        "click: element [{idx}] (pid {pid}) has no usable on-screen bounds \
                         ({reason}); a real pointer click cannot reach it and this click \
                         shape (button {button} × {count}{}) has no AT-SPI action form. No \
                         input was sent. Open the containing menu first, re-snapshot with \
                         get_window_state, or click by pixel from a screenshot.",
                        if modifiers.is_empty() { String::new() } else { format!(", modifiers {modifiers:?}") }
                    ))
                    .with_structured(json!({
                        "code": "element_bounds_unavailable",
                        "effect": "none",
                        "element_index": idx,
                        "reason": reason,
                        "suggestion": "open the containing menu first, or re-snapshot with get_window_state and click by x/y",
                    }));
                }
                crate::overlay::send_command_for(
                    cursor_id.to_owned(),
                    cursor_overlay::OverlayCommand::PinAbove(xid),
                );
                let observed_for_ax = observed.clone();
                let result = spawn_blocking_bounded(
                    "foreground element action",
                    foreground_budget(0),
                    move || {
                        crate::interaction::with_x11_foreground(
                            xid,
                            crate::input::ForegroundOptions::pointer(),
                            crate::interaction::session_policy().click,
                            || crate::atspi::perform_action_observed(&observed_for_ax),
                        )
                    },
                )
                .await;
                match result {
                    Ok(Ok(((action, suspected_noop, unacknowledged), report))) => {
                        let mut extra = serde_json::Map::new();
                        extra.insert("ax_action".into(), json!(action));
                        extra.insert("bounds_reason".into(), json!(reason));
                        if suspected_noop {
                            extra.insert("effect".into(), json!("suspected_noop"));
                            extra.insert("escalation".into(), non_ax_escalation());
                        } else if unacknowledged {
                            // No doAction reply arrived in time: never let a
                            // coincidental window-change observation promote
                            // this to `confirmed` — the AT-SPI layer itself
                            // never confirmed dispatch, let alone effect.
                            extra.insert("effect".into(), json!("unverifiable"));
                            extra.insert("verified".into(), json!(false));
                            extra.insert(
                                "note".into(),
                                json!(
                                    "no acknowledgement received for the doAction call within \
                                     the AT-SPI timeout; its effect is unknown"
                                ),
                            );
                        }
                        ToolResult::text(format!(
                            "Clicked element [{idx}] (pid {pid}) through its AT-SPI action \
                             \"{action}\" with the window activated (delivery_mode=foreground, \
                             path=ax_fg, focus_after={}): the element had no usable \
                             on-screen bounds ({reason}), so no pointer was moved.{}{}",
                            report.focus_after.as_str(),
                            match &report.window_change {
                                Some(change) => format!(" {change}."),
                                None => " Unconfirmed. Check the image.".to_owned(),
                            },
                            report.focus_note()
                        ))
                        .with_structured(foreground_structured("ax_fg", report, extra))
                    }
                    Ok(Err(error)) => foreground_ax_action_error(pid, idx, &reason, error),
                    Err(e) => ToolResult::error(format!("Task error: {e}")),
                }
            }
        }
    }
}

/// The result for a failed AT-SPI action of an X11 foreground element click
/// whose element has no usable bounds. A `doAction` that failed after it was
/// sent may have clicked, so it is an unknown outcome, never the
/// "no input was sent" bounds refusal that invites a second click.
fn foreground_ax_action_error(
    pid: u32,
    idx: usize,
    reason: &str,
    error: anyhow::Error,
) -> ToolResult {
    if crate::atspi::input_may_have_landed(&error) {
        return atspi_click_outcome_unknown(
            &format!("element [{idx}] (pid {pid})"),
            crate::input::delivery::DeliveryMode::Foreground,
            &error,
        );
    }
    if error.is::<crate::atspi::native::CachedElementGone>() {
        return ToolResult::error(format!(
            "click: stale_element_token: observed AT-SPI object [{idx}] is no \
             longer present ({error}); re-snapshot with get_window_state"
        ))
        .with_structured(json!({
            "code": "stale_element_token",
            "effect": "none",
        }));
    }
    if crate::input::foreground::error_code(&error).is_some() {
        return input_error_result(error);
    }
    ToolResult::error(format!(
        "click: element [{idx}] (pid {pid}) has no usable on-screen bounds \
         ({reason}) and its AT-SPI action failed ({error:#}); no input was \
         sent. Open the containing menu first, re-snapshot with \
         get_window_state, or click by pixel from a screenshot."
    ))
    .with_structured(json!({
        "code": "element_bounds_unavailable",
        "effect": "none",
        "element_index": idx,
        "reason": reason,
        "ax_error": format!("{error:#}"),
    }))
}

#[cfg(test)]
#[test]
fn a_boundless_foreground_click_whose_action_may_have_landed_is_not_refused() {
    let sent = anyhow::Error::new(crate::atspi::InputMayHaveLanded(
        "doAction failed: raised after acting".into(),
    ));
    let result = foreground_ax_action_error(123, 4, "menu_closed", sent);
    assert_eq!(result.is_error, Some(true));
    let wire = serde_json::to_value(&result).unwrap();
    let structured = &wire["structuredContent"];
    assert_ne!(
        structured["code"], "element_bounds_unavailable",
        "{structured}"
    );
    assert_eq!(structured["effect"], "unverifiable");
    assert_eq!(structured["delivery"], json!({"mode": "unknown"}));
    assert!(structured.get("escalation").is_none(), "{structured}");
    assert!(structured.get("suggestion").is_none(), "{structured}");
    let text = wire["content"][0]["text"].as_str().unwrap();
    assert!(!text.contains("no input was sent"), "{text}");
    assert!(text.contains("before clicking again"), "{text}");

    // An action that failed before it was sent keeps the bounds refusal.
    let unsent = anyhow::anyhow!("element has no Action interface");
    let refusal = foreground_ax_action_error(123, 4, "menu_closed", unsent);
    let wire = serde_json::to_value(&refusal).unwrap();
    assert_eq!(
        wire["structuredContent"]["code"],
        "element_bounds_unavailable"
    );
    assert_eq!(wire["structuredContent"]["effect"], "none");
}

/// Decide whether a foreground element click has a real point to press.
/// Returns the window to activate (when the process has one) and the
/// placement decision. Runs blocking X11 / AT-SPI queries.
fn decide_foreground_element_placement(
    pid: u32,
    observed: &crate::atspi::snapshot::CachedElement,
    xid_hint: Option<u64>,
    placement: Option<(u64, f64, f64)>,
) -> (Option<u64>, ForegroundElementPlacement) {
    let xid = xid_hint
        .or_else(|| placement.map(|(xid, ..)| xid).filter(|xid| *xid != 0))
        .or_else(|| {
            crate::x11::list_windows(Some(pid))
                .into_iter()
                .next()
                .map(|w| w.xid)
        });
    // The object's own state decides whether it is on screen at all: a menu
    // item in a closed menu still answers a (stale or zero) extent.
    let showing = match crate::atspi::element_showing_observed(observed) {
        Ok(showing) => Some(showing),
        Err(error) => {
            tracing::debug!(
                "foreground element [{}] showing-state unavailable: {error:#}",
                observed.key
            );
            None
        }
    };
    if showing == Some(false) {
        return (
            xid,
            ForegroundElementPlacement::NoPoint {
                reason: format!(
                    "the {} is not showing (its menu or page is closed)",
                    observed.role
                ),
            },
        );
    }
    let Some((placed_xid, sx, sy)) = placement.filter(|(xid, ..)| *xid != 0) else {
        return (
            xid,
            ForegroundElementPlacement::NoPoint {
                reason: "no usable on-screen bounds were resolved for it".to_owned(),
            },
        );
    };
    let (px, py) = (sx.round() as i32, sy.round() as i32);
    let inside = |w: &crate::x11::WindowInfo| {
        px >= w.x && py >= w.y && px < w.x + w.width as i32 && py < w.y + w.height as i32
    };
    if crate::x11::window_info(placed_xid).is_some_and(|w| inside(&w)) {
        return (
            xid,
            ForegroundElementPlacement::Point {
                xid: placed_xid,
                sx,
                sy,
            },
        );
    }
    // The centre is outside the named window: a popup menu of the same
    // process (an open menu's item) is the one legitimate case.
    if let Some(popup) = crate::input::popup_under_screen_point(px, py) {
        if popup.pid.is_none_or(|p| p == pid) {
            return (
                xid,
                ForegroundElementPlacement::Point {
                    xid: placed_xid,
                    sx,
                    sy,
                },
            );
        }
    }
    (
        xid,
        ForegroundElementPlacement::NoPoint {
            reason: format!(
                "its centre ({px}, {py}) lies outside window {placed_xid} and every popup of \
                 pid {pid}"
            ),
        },
    )
}

#[async_trait]
impl Tool for ClickTool {
    fn def(&self) -> &ToolDef {
        CLICK_DEF.get_or_init(|| ToolDef {
            name: "click".into(),
            description: "Prefer `pid` and `element_token` from the latest window tree. For a missing or \
                custom-drawn target, use window_id and window screenshot x/y (from_zoom:true for zoom \
                pixels). Out-of-window points are refused. Check window_point and screen_point in the \
                result.\n\
                \n\
                Background pixel clicks try the accessible action or container selection first, then the \
                virtual pointer. A newly opened menu returns popup.window_id for get_window_state. X11 \
                supports left, middle, right and modifiers. Native Wayland accepts only unmodified left \
                clicks.".into(),
            input_schema: json!({
                // `pid` is conditionally required (validated in code: needed for
                // window/element clicks, omitted for windowless scope="desktop"),
                // so it is NOT pinned in `required` — matches the click→[] canon
                // in cua_driver_core::tool_schema.
                "type":"object","required":[],"properties":{
                    "session": cua_driver_core::tool_schema::session_schema(),
                    "cursor_id":{"type":"string","description":"Optional multi-cursor instance id. Default: 'default'."},
                    "pid":{"type":"integer","description":"Target process ID. Required unless scope is \"desktop\" or element_token is supplied (the token carries the pid)."},
                    "window_id":{"type":"integer","description":"Window id from list_windows. Required with x/y or element_index; optional with element_token (the token carries it)."},
                    "x":{"type":"number","description":"Window-local pixel X of the target window's own get_window_state screenshot (0..screenshot_width). For get_desktop_state pixels pass scope:\"desktop\" (or coordinate_frame:\"desktop\")."},
                    "y":{"type":"number","description":"Window-local pixel Y of the target window's own get_window_state screenshot (0..screenshot_height); see x."},
                    "element_token": cua_driver_core::tool_schema::element_token_schema(),
                    "capture_id":{"type":"string","description":"Optional one-shot binding to the exact PNG returned by get_window_state or get_desktop_state. When present, x/y are interpreted in that capture and admitted before native dispatch."},
                    // Shape matches the shared button_schema() canon (string +
                    // [left,right,middle]); kept inline to carry the Linux/Wayland
                    // back-compat prose the click button-schema test asserts on.
                    "button":{"type":"string","enum":["left","right","middle"],"description":"Mouse button. Default: \"left\" (legacy back-compat). X11: routed via ButtonPress/Release with the matching evdev code. Native Wayland: only left-button is supported via the virtual-pointer protocol; right/middle return an error."},
                    "count":{"type":"integer","minimum":1,"maximum":3,"description":"Number of clicks in one press train: 1 (default), 2 = double-click, 3 = triple-click (line/paragraph selection). There is no separate triple_click tool — pass count: 3 here."},
                    "modifier": cua_driver_core::tool_schema::modifier_schema(),
                    "from_zoom":{"type":"boolean","description":"Set true after a zoom call to auto-translate zoom-image pixel coordinates back to full-window space."},
                    "scope":{"type":"string","enum":["window","desktop"],"default":"window","description":"Coordinate frame (default \"window\"). Pass \"desktop\" with x,y and no pid/window_id for a screen-absolute click in get_desktop_state coordinates."},
                    "coordinate_frame": coordinate_frame_schema(),
                    "delivery_mode": crate::input::delivery::delivery_mode_schema()
                },"additionalProperties":false
            }),
            read_only: false, destructive: true, idempotent: false, open_world: true,
        })
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let cursor_id = resolve_cursor_key(&args);
        let modifiers: Vec<String> = args.str_array("modifier");

        // ── Window-less screen-absolute branch (desktop target) ───────────────
        // x,y with NO pid and NO window_id → TRUE SCREEN pixels. Foreground,
        // desktop-scope click (the Linux peer of the Windows WindowFromPoint /
        // macOS global-HID path). Require an explicit desktop target.
        let has_pid = args.get("pid").map(|v| !v.is_null()).unwrap_or(false);
        let has_window_id = args.get("window_id").map(|v| !v.is_null()).unwrap_or(false);
        let has_xy = args.get("x").map(|v| v.is_number()).unwrap_or(false)
            && args.get("y").map(|v| v.is_number()).unwrap_or(false);
        if args.get("capture_id").is_some() && !has_xy {
            return ToolResult::error("click.capture_id requires both x and y coordinates.")
                .with_structured(json!({ "code": "invalid_arguments" }));
        }
        if has_xy && !has_pid && !has_window_id {
            let (input, n) = match parse_desktop_click_args(&args) {
                Ok(parsed) => parsed,
                Err(result) => return result,
            };
            if !modifiers.is_empty() {
                if let Some(refusal) = keys_refused_for_focused_app_while_action_runs().await {
                    return refusal;
                }
            }
            let button = parse_mouse_button(input.button.unwrap_or(ClickButton::Left).as_str());
            let space = match desktop_input_space().await {
                Ok(space) => space,
                Err(error) => {
                    return ToolResult::error(format!("desktop-scope click failed: {error}"))
                }
            };
            let (action_x, action_y) = if let Some(capture_id) = args.opt_str("capture_id") {
                match crate::capture_action_frame::admit_desktop_click(
                    &self.state.capture_service,
                    &args,
                    &capture_id,
                    input.x,
                    input.y,
                ) {
                    Ok(point) => point,
                    Err(error) => return capture_admission_error(error),
                }
            } else {
                (input.x, input.y)
            };
            let sx = action_x.round() as i32;
            let sy = action_y.round() as i32;
            // Glide the agent-cursor overlay to the click point first (the macOS
            // / Windows desktop paths already do this). Without it the overlay
            // sits idle elsewhere while only the real pointer warps, so a viewer
            // sees the cursor "click somewhere else."
            // The overlay draws in layout coordinates, like the input below.
            let (overlay_x, overlay_y) = space.to_layout(sx, sy);
            let arrival = prepare_desktop_click_cursor(
                desktop_click_awaits_cursor_arrival(
                    crate::wayland::is_wayland()
                        && crate::overlay::wayland_overlay_backend()
                            == crate::overlay::WaylandOverlayBackend::LayerShell,
                    crate::overlay::draws_cursor(&cursor_id),
                ),
                async {
                    self.state.cursor_registry.set_enabled(&cursor_id, true);
                    self.state.cursor_registry.update_position(
                        &cursor_id,
                        f64::from(overlay_x),
                        f64::from(overlay_y),
                    );
                    emit_cursor_hook(
                        &cursor_id,
                        f64::from(overlay_x),
                        f64::from(overlay_y),
                        false,
                    );
                    crate::wayland::overlay::animate_and_wait(
                        cursor_id.clone(),
                        f64::from(overlay_x),
                        f64::from(overlay_y),
                    )
                    .await
                },
                reveal_pointer_action_for(
                    &self.state,
                    &cursor_id,
                    f64::from(overlay_x),
                    f64::from(overlay_y),
                    false,
                ),
            )
            .await;
            if let Err(error) = arrival {
                return ToolResult::error(error.to_string());
            }
            let r = spawn_blocking_bounded("desktop click", foreground_budget(0), move || {
                if crate::wayland::is_wayland() && !modifiers.is_empty() {
                    anyhow::bail!(
                        "modified desktop clicks are unavailable on native Wayland: \
                         the virtual-pointer route cannot carry keyboard modifier state"
                    );
                }
                let modifier_refs: Vec<&str> = modifiers.iter().map(String::as_str).collect();
                crate::routes::routes().click_desktop(&space, (sx, sy), n, button, &modifier_refs)
            })
            .await;
            if matches!(&r, Ok(Ok(()))) {
                emit_cursor_hook(&cursor_id, f64::from(overlay_x), f64::from(overlay_y), true);
                crate::overlay::send_command_for(
                    cursor_id,
                    cursor_overlay::OverlayCommand::ClickPulse {
                        x: f64::from(overlay_x),
                        y: f64::from(overlay_y),
                    },
                );
            }
            return match r {
                // Screen-absolute click — never driver-verifiable (no
                // read-back); the caller confirms via screenshot.
                Ok(Ok(())) => ToolResult::text(format!(
                    "✅ Sent screen-absolute click at ({sx},{sy}) (desktop scope)."
                ))
                .with_structured(
                    json!({ "path": if crate::wayland::is_wayland() { "wayland_desktop" } else { "xtest_desktop" }, "verified": false, "effect": "unverifiable" }),
                ),
                Ok(Err(e)) if crate::input::foreground::error_code(&e).is_some() => {
                    input_error_result(e)
                }
                Ok(Err(e)) => ToolResult::error(format!("desktop-scope click failed: {e}")),
                Err(e) => ToolResult::error(format!("task error: {e}")),
            };
        }

        let pid = match args.require_u32("pid") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let delivery = crate::input::delivery::DeliveryMode::from_args(&args);
        // A foreground click presses its modifiers as real keys.
        if delivery.is_foreground() && !modifiers.is_empty() {
            if let Some(refusal) = keys_refused_while_action_runs(pid, 0).await {
                return refusal;
            }
        }
        let count = click_train(args.u64_or("count", 1));
        let isolated_background = isolated_hyprland_background(delivery);
        let button = match parse_window_click_button(&args) {
            Ok(button) => button,
            Err(error) => return error,
        };

        // Surface 6: element_token / element_index precedence resolution.
        // We resolve before the legacy `opt_u64("element_index")` branch
        // so a token-only call (no integer arg) still takes the element path.
        let capture_id_arg = args.opt_str("capture_id");
        let window_id_arg = args.opt_u64("window_id");
        let resolved = match self.state.snapshots.resolve(pid as i32, &args) {
            Ok(r) => r,
            Err(e) => return e,
        };
        let token = match prove_token_element(pid, &resolved, "click").await {
            Ok(token) => token,
            Err(refusal) => return refusal,
        };
        if let Some(refusal) = refuse_if_disabled(pid, &resolved, "click").await {
            return refusal;
        }
        let elem_idx_resolved: Option<usize> = match &resolved {
            cua_driver_core::element_token::ResolvedElement::Element { element_index, .. } => {
                Some(*element_index)
            }
            cua_driver_core::element_token::ResolvedElement::None => None,
        };
        let window_id_resolved: Option<u64> = match &resolved {
            cua_driver_core::element_token::ResolvedElement::Element { window_id, .. } => {
                Some(*window_id)
            }
            cua_driver_core::element_token::ResolvedElement::None => window_id_arg,
        };

        if capture_id_arg.is_some() && elem_idx_resolved.is_some() {
            return ToolResult::error(
                "click.capture_id is only valid with x/y coordinates, not an element target.",
            )
            .with_structured(json!({ "code": "invalid_arguments" }));
        }

        if let Some(token) = token {
            // The observed element: its proven AT-SPI identity and the frame
            // the snapshot recorded. Every route below acts on that identity
            // (or its cached frame); the live ordinal `idx` is only an
            // address within the snapshot, never used to retarget.
            let idx = token.index;
            let observed = token.observed.clone();
            let xid_hint = window_id_resolved;
            // Resolve the element's screen center + its window FIRST, so the
            // agent cursor glides to the target *before* the click fires —
            // matching the coordinate path below and the macOS/Windows backends.
            // Previously perform_action ran inside this spawn_blocking, so the
            // app updated before the cursor visibly arrived.
            // Bounded: resolving bounds re-walks the AT-SPI tree, which on a
            // large GTK/VCL tree can stall for minutes; a missing placement
            // degrades to the AX action (background) or a refusal (foreground).
            let placed = token.clone();
            let placement = tokio::time::timeout(
                ELEMENT_AX_BUDGET,
                tokio::task::spawn_blocking(move || -> anyhow::Result<(u64, f64, f64)> {
                    let (cx, cy) = element_screen_center(pid, &placed, xid_hint)?;
                    let xid = xid_hint
                        .or_else(|| {
                            crate::x11::list_windows(Some(pid))
                                .into_iter()
                                .next()
                                .map(|w| w.xid)
                        })
                        .unwrap_or(0);
                    Ok((xid, cx, cy))
                }),
            )
            .await;
            let placement = match placement {
                Ok(Ok(placement)) => placement,
                Ok(Err(error)) => Err(anyhow::anyhow!("task error: {error}")),
                Err(_elapsed) => Err(anyhow::anyhow!("element placement timed out")),
            };
            let placement = match element_click_placement(placement, xid_hint) {
                Ok(placement) => placement,
                Err(refusal) => return refusal,
            };
            // X11 foreground element click: behave like a user — activate the
            // window and XTest-click the element's screen centre. No AT-SPI
            // action, no second tree walk. Element bounds come from the
            // (bounded) placement above.
            if delivery.is_foreground()
                && !crate::wayland::is_wayland()
                && !hyprland_foreground(delivery)
            {
                return self
                    .foreground_element_click(
                        &cursor_id, pid, idx, &observed, xid_hint, placement, button, count,
                        &modifiers,
                    )
                    .await;
            }
            reveal_element_click_placement(&self.state, &cursor_id, placement, observed.bounds)
                .await;

            // Chromium can execute a genuine AT-SPI action without focus. Try
            // that route before applying its background synthetic-input gate.
            // Plain Hyprland foreground clicks also retain semantic activation
            // for offscreen controls; other pointer gestures need raw input.
            let foreground_hyprland = hyprland_foreground(delivery);
            if foreground_hyprland && window_id_resolved.is_none() {
                return foreground_hyprland_refusal(
                    "an exact window_id or window-bound element token is required",
                );
            }
            // An AT-SPI action can open a menu or press a button, but it cannot
            // give an entry / spin button / slider the widget focus a following
            // type_text needs (GIMP spin scales, VS Code settings inputs). With
            // the MPX real pointer available, click those like a user would.
            let needs_real_click = element_needs_real_click(&observed.role);
            // A menu / menu item's `doAction` is declined or silently ignored
            // by LibreOffice VCL (and opens GTK menus without the pointer
            // grab a following item click expects): with a real pointer, press
            // it like a user would and let the popup be listed. That holds
            // for an entry that is on screen (SHOWING: a menubar entry, an
            // item of an open GTK3 / VCL popup). A menu item that is not
            // showing has no point to press: gail (GTK2, GIMP) never marks
            // menu items SHOWING, open or closed, and an item of a closed
            // menu is still reached through its AT-SPI `click` action (the
            // same rule the foreground route applies), so those keep the
            // action route.
            let real_pointer = !delivery.is_foreground()
                && !crate::wayland::is_wayland()
                && crate::input::real_pointer_input_available();
            let menu_entry_on_screen = real_pointer && element_is_menu_role(&observed.role) && {
                // A bounded D-Bus round-trip: off the runtime thread.
                let observed_for_state = observed.clone();
                let showing = tokio::task::spawn_blocking(move || {
                    crate::atspi::element_showing_observed(&observed_for_state)
                })
                .await;
                !matches!(showing, Ok(Ok(false)))
            };
            let real_click_role = real_pointer && (needs_real_click || menu_entry_on_screen);
            // Without a real pointer, an editable / table cell cannot take a
            // background click that gives it focus: refuse instead of firing
            // an AT-SPI action whose effect is not a click.
            if !delivery.is_foreground()
                && !crate::wayland::is_wayland()
                && needs_real_click
                && !crate::input::real_pointer_input_available()
            {
                if let Some(refusal) = unavailable_chromium_background(pid, delivery) {
                    return refusal;
                }
                return crate::input::delivery::background_unavailable_error(
                    crate::input::delivery::BackgroundUnavailable::FocusedInputOnly,
                );
            }
            if !real_click_role
                && element_click_prefers_ax(
                    foreground_hyprland,
                    button,
                    count,
                    !modifiers.is_empty(),
                )
            {
                let observed_for_ax = observed.clone();
                let guard_pid = element_ax_guard_pid(
                    delivery.is_foreground(),
                    crate::wayland::is_wayland(),
                    pid,
                );
                // Keep a missing AT-SPI action distinct from a guard or worker
                // failure, matching `atspi_write`: returning a recoverable miss
                // as `Err` from the worker body revokes `Dispatch` and collapses
                // `operation_deadline` to `Instant::now()` for the fallback and
                // any trailing `run_steps` observation.
                let (ax_outcome, guard) = match tokio::time::timeout(
                    ELEMENT_AX_BUDGET,
                    cua_driver_core::desktop_state::spawn_blocking(move || match guard_pid {
                        // Background on X11/XWayland: an AT-SPI action can open
                        // a menu (GTK/VCL grab the keyboard and activate the
                        // toplevel) or map a dialog mutter then focuses.
                        // Snapshot, act, restore.
                        Some(pid) => crate::input::focus_guard::accessibility(
                            pid,
                            window_id_resolved.unwrap_or_default(),
                            || Ok(crate::atspi::perform_action_observed(&observed_for_ax)),
                        ),
                        None => Ok((
                            crate::atspi::perform_action_observed(&observed_for_ax),
                            None,
                        )),
                    }),
                )
                .await
                {
                    Ok(Ok(Ok(outcome))) => outcome,
                    Ok(Ok(Err(error))) => return input_error_result(error),
                    Ok(Err(error)) => return ToolResult::error(format!("Task error: {error}")),
                    Err(_elapsed) => return element_ax_timeout(idx),
                };
                match ax_outcome {
                    Ok((_action, suspected_noop, unacknowledged)) => {
                        let mut structured = json!({
                            "path": "ax",
                            "verified": false,
                            "effect": if suspected_noop { "suspected_noop" } else { "unverifiable" },
                        });
                        if suspected_noop {
                            structured["escalation"] = non_ax_escalation();
                        } else if unacknowledged {
                            structured["note"] = json!(
                                "no acknowledgement received for the doAction call within the \
                                 AT-SPI timeout; its effect is unknown"
                            );
                        }
                        return note_action_still_running(
                            attach_focus_guard(
                                ToolResult::text(format!("Clicked element [{idx}] (pid {pid})."))
                                    .with_structured(structured),
                                guard.as_ref(),
                            ),
                            pid,
                        )
                        .await;
                    }
                    // The observed object is gone: the snapshot is stale. Refuse
                    // rather than retarget whatever now lives at that index.
                    Err(error) if error.is::<crate::atspi::native::CachedElementGone>() => {
                        return ToolResult::error(format!(
                            "AT-SPI element click failed: stale_element_token: observed \
                             AT-SPI object [{idx}] is no longer present ({error}); \
                             re-snapshot with get_window_state"
                        ))
                        .with_structured(json!({
                            "code": "stale_element_token",
                            "effect": "none",
                        }));
                    }
                    // AT-SPI errors can arrive after dispatch. Do not introduce a
                    // primary-seat replay when its semantic outcome is uncertain.
                    Err(_) if foreground_hyprland => return foreground_ax_click_unknown(pid, idx),
                    // A doAction that failed after it was sent may have clicked: a
                    // pointer click on top of it would click twice.
                    Err(error) if crate::atspi::input_may_have_landed(&error) => {
                        return atspi_click_outcome_unknown(
                            &format!("element [{idx}] (pid {pid})"),
                            delivery,
                            &error,
                        );
                    }
                    Err(_) => {}
                }
                if let Err(error) = cua_driver_core::desktop_state::Dispatch::current().check() {
                    return input_error_result(error);
                }
            }
            if foreground_hyprland {
                if !modifiers.is_empty() {
                    return foreground_hyprland_refusal("modified clicks are unsupported");
                }
                let Some(xid) = window_id_resolved else {
                    return foreground_hyprland_refusal(
                        "an exact window_id or window-bound element token is required",
                    );
                };
                let point = tokio::task::spawn_blocking(move || {
                    resolve_element_local_coords(pid, &token, Some(xid))
                })
                .await;
                let (x, y) = match point {
                    Ok(Ok((_, x, y))) => (x, y),
                    _ => {
                        return foreground_hyprland_refusal(
                            "could not resolve exact element coordinates",
                        )
                    }
                };
                return foreground_hyprland_action(
                    &args,
                    pid,
                    xid,
                    crate::wayland::hyprland_input::Action::Click {
                        x,
                        y,
                        button: u32::from(button),
                        count,
                    },
                )
                .await;
            }
            if isolated_background {
                if !modifiers.is_empty() {
                    return isolated_hyprland_refusal(
                        "modified element clicks are unavailable on native Wayland: \
                         isolated input does not carry pointer modifier state",
                    );
                }
                let Some(exact_xid) = window_id_resolved else {
                    return isolated_hyprland_refusal(
                        "an exact window_id or window-bound element token is required",
                    );
                };
                let owner = named_session_cursor_key(&args);
                let (_cancellation, dispatch) =
                    match spawn_isolated_hyprland(&args, move |cancellation| {
                        let (_, x, y) = resolve_element_local_coords(pid, &token, Some(exact_xid))?;
                        crate::wayland::hyprland_input::execute(
                            owner,
                            pid,
                            exact_xid,
                            crate::wayland::hyprland_input::Action::Click {
                                x,
                                y,
                                button: u32::from(button),
                                count,
                            },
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
            if crate::wayland::is_wayland() {
                if !modifiers.is_empty() {
                    return input_error_result(anyhow::anyhow!(
                        "modified element clicks are unavailable on native Wayland: the pointer route cannot carry keyboard modifier state"
                    ));
                }
                if !delivery.is_foreground() {
                    return crate::input::delivery::background_unavailable_error(
                        crate::input::delivery::BackgroundUnavailable::FocusedInputOnly,
                    );
                }
                return input_error_result(anyhow::anyhow!(
                    "foreground_unavailable: this Wayland element has no pointer fallback. Use invoke_menu for a menu command or click a verified pixel with x and y."
                ));
            }

            // The AX route was unavailable. Fall back to a real MPX pointer
            // click at the element (no focus steal), then to a target-addressed
            // X11 event for toolkits that accept it.
            let cursor_id_for_fallback = cursor_id.clone();
            let result = spawn_blocking_bounded(
                "element click",
                foreground_budget(0),
                move || -> anyhow::Result<PointerRoute> {
                    let modifier_refs: Vec<&str> = modifiers.iter().map(String::as_str).collect();
                    let (xid2, lx, ly) = checked_element_local_coords(pid, &token, xid_hint)?;
                    // An explicit X11 foreground request needs the real XTest path
                    // even for a plain click. Some native widgets (notably GTK
                    // selectable rows) expose bounds but no AT-SPI Action and
                    // ignore a targeted XSendEvent; limiting XTest to modified
                    // clicks made those rows addressable but not selectable.
                    if delivery.is_foreground() {
                        let (_, sx, sy) = placement
                            .ok_or_else(|| anyhow::anyhow!("element screen bounds unavailable"))?;
                        crate::interaction::with_x11_foreground(
                            xid2,
                            crate::input::ForegroundOptions::pointer(),
                            crate::interaction::session_policy().click,
                            || {
                                crate::input::send_click_xtest_desktop_with_modifiers(
                                    sx.round() as i32,
                                    sy.round() as i32,
                                    button,
                                    count,
                                    &modifier_refs,
                                )
                            },
                        )
                        .map(|((), report)| PointerRoute::Foreground {
                            menu_open: report.menu_open,
                        })
                    } else {
                        let click = || {
                            if modifier_refs.is_empty() {
                                x11_pixel_click_no_focus_steal(
                                    &cursor_id_for_fallback,
                                    xid2,
                                    lx as i32,
                                    ly as i32,
                                    button,
                                    count,
                                )
                            } else {
                                crate::input::send_click_with_modifiers(
                                    xid2,
                                    lx as i32,
                                    ly as i32,
                                    count,
                                    button,
                                    &modifier_refs,
                                )
                                .map(|()| PointerRoute::Synthetic)
                            }
                        };
                        x11_background_click(pid, click)
                    }
                },
            )
            .await;
            let mode_label = if delivery.is_foreground() {
                "foreground"
            } else {
                "background"
            };
            return match result {
                // The MPX route reports its cheap post-checks (screen region
                // around the element, focus untouched); the other routes stay
                // unverifiable and the caller confirms via screenshot.
                Ok(Ok(route)) => {
                    attach_focused_cell(
                        ToolResult::text(format!(
                            "Pointer click on [{idx}] (pid {pid}) {}",
                            route.text_suffix(mode_label)
                        ))
                        .with_structured(route.structured(mode_label)),
                        pid,
                    )
                    .await
                }
                Ok(Err(e)) => input_error_result(e.context("AT-SPI element click failed")),
                Err(e) => ToolResult::error(format!("Task error: {e}")),
            };
        }

        // Chromium drops background pointer events, but on X11 the AT-SPI
        // action of the control under a plain left click still lands: that
        // route tries it first and refuses only on a miss.
        let plain_left = button == 1 && count == 1 && modifiers.is_empty();
        let chromium_atspi_only = match (!isolated_background)
            .then(|| unavailable_chromium_background(pid, delivery))
            .flatten()
        {
            Some(refusal) if crate::wayland::is_wayland() || !plain_left => return refusal,
            refusal => refusal.is_some(),
        };

        // Coordinate-based path.
        if let Some(refusal) = require_point_args("click", &args) {
            return refusal;
        }
        let xid = match args.opt_u64("window_id") {
            Some(v) => v,
            None => return ToolResult::error("Provide either element_token or window_id + x/y."),
        };
        let desktop_frame = desktop_frame_requested(&args);
        let from_zoom = args.bool_or("from_zoom", false);
        let mut x = args.f64_or("x", 0.0);
        let mut y = args.f64_or("y", 0.0);
        if capture_id_arg.is_some() && from_zoom {
            return ToolResult::error(
                "click.capture_id cannot be combined with from_zoom; use coordinates from the published capture.",
            )
            .with_structured(json!({ "code": "invalid_arguments" }));
        }
        if capture_id_arg.is_some() && desktop_frame {
            return ToolResult::error(
                "click.capture_id cannot be combined with desktop-frame coordinates; use coordinates from the published capture.",
            )
            .with_structured(json!({ "code": "invalid_arguments" }));
        }
        let native_refusal = (!isolated_background)
            .then(|| unavailable_wayland_focused_input_background(delivery, true))
            .flatten();
        // The screenshot point the capture was bound to, before it is mapped.
        let capture_point = (x, y);
        if desktop_frame {
            // Desktop pixels: no zoom/screenshot scaling; translated once below.
            if let Some(refusal) = native_refusal {
                return refusal;
            }
        } else if let Some(capture_id) = capture_id_arg.clone() {
            if let Some(refusal) = native_refusal {
                return refusal;
            }
            // A click that may still be refused after its point is mapped (a
            // Chromium background click that finds no accessible control)
            // must not spend the one-shot capture: the foreground retry
            // reuses it. Spend it once the click is dispatched.
            let admitted = if chromium_atspi_only {
                crate::capture_action_frame::preview_window_click(
                    &self.state.capture_service,
                    &args,
                    &capture_id,
                    pid,
                    xid,
                    x,
                    y,
                )
            } else {
                crate::capture_action_frame::admit_window_click(
                    &self.state.capture_service,
                    &args,
                    &capture_id,
                    pid,
                    xid,
                    x,
                    y,
                )
            };
            match admitted {
                Ok(point) => (x, y) = point,
                Err(error) => return capture_admission_error(error),
            }
        } else {
            let context = match coordinate_click_context(native_refusal, || {
                if from_zoom {
                    self.state
                        .zoom_context(&args, pid, Some(xid))
                        .map(CoordinateContext::Zoom)
                } else {
                    screenshot_scale(&self.state, &args, pid, Some(xid))
                        .map(CoordinateContext::Screenshot)
                }
            }) {
                Ok(context) => context,
                Err(refusal) => return refusal,
            };
            match context {
                CoordinateContext::Zoom(context) => {
                    (x, y) = context.zoom_to_window(x, y);
                }
                CoordinateContext::Screenshot(scale) => {
                    x *= scale;
                    y *= scale;
                }
            }
        }
        if desktop_frame {
            match tokio::task::spawn_blocking(move || desktop_to_window_local(xid, x, y)).await {
                Ok(Ok((lx, ly))) => {
                    x = lx;
                    y = ly;
                }
                Ok(Err(e)) => return desktop_frame_unmapped(xid, e),
                Err(e) => return ToolResult::error(format!("Task error: {e}")),
            }
        }

        crate::overlay::send_command_for(
            cursor_id.clone(),
            cursor_overlay::OverlayCommand::PinAbove(xid),
        );
        // Resolve the screen point the cursor glides to. Tool coordinates are
        // always window-local screenshot pixels; native Wayland translates
        // through compositor/AT-SPI geometry while X11 uses XTranslateCoordinates.
        let wayland_output_point = if crate::wayland::is_wayland() {
            match crate::wayland::window_local_to_output(xid, x.round() as i32, y.round() as i32) {
                Ok(point) => Some(point),
                Err(error) => return input_error_result(error),
            }
        } else {
            None
        };
        let glide_target = if let Some(AimedPoint {
            point: (sx, sy), ..
        }) = wayland_output_point
        {
            Some((sx as f64, sy as f64))
        } else {
            tokio::task::spawn_blocking(move || window_local_to_screen(xid, x, y))
                .await
                .ok()
                .and_then(|r| r.ok())
        };
        if let Some((sx, sy)) = glide_target {
            reveal_pointer_action_for(&self.state, &cursor_id, sx, sy, true).await;
        }

        let (xi, yi) = (x as i32, y as i32);
        let pixel_screen_point =
            glide_target.map(|(sx, sy)| (sx.round() as i32, sy.round() as i32));
        let aimed = wayland_output_point.unwrap_or_else(|| (xi, yi).into());
        let (output_x, output_y) = aimed.point;
        if hyprland_foreground(delivery) {
            if !modifiers.is_empty() {
                return foreground_hyprland_refusal("modified clicks are unsupported");
            }
            if window_id_resolved.is_none() {
                return foreground_hyprland_refusal("an exact window_id is required");
            }
            return foreground_hyprland_action(
                &args,
                pid,
                xid,
                crate::wayland::hyprland_input::Action::Click {
                    x,
                    y,
                    button: u32::from(button),
                    count,
                },
            )
            .await;
        }
        if isolated_background {
            if !modifiers.is_empty() {
                return isolated_hyprland_refusal(
                    "modified clicks are unsupported by isolated input",
                );
            }
            if button == 1 && count == 1 {
                let semantic = tokio::task::spawn_blocking(move || {
                    crate::atspi::perform_action_at_screen_point(pid, xid, output_x, output_y)
                })
                .await;
                match &semantic {
                    Ok(Ok(Some(_))) => {
                        return ToolResult::text("Dispatched AT-SPI click.").with_structured(
                            json!({
                                "path": "wayland_atspi", "verified": false, "effect": "unverifiable"
                            }),
                        );
                    }
                    // Sent and failed: an isolated pointer click would click twice.
                    Ok(Err(error)) if crate::atspi::input_may_have_landed(error) => {
                        return atspi_click_outcome_unknown(
                            &format!("the point ({x:.1}, {y:.1})"),
                            delivery,
                            error,
                        );
                    }
                    _ => {}
                }
            }
            return isolated_hyprland_action(
                &args,
                pid,
                xid,
                crate::wayland::hyprland_input::Action::Click {
                    x,
                    y,
                    button: u32::from(button),
                    count,
                },
            )
            .await;
        }
        let cursor_id_for_task = cursor_id.clone();
        let modifiers_for_task = modifiers.clone();
        // delivery_mode: background (default) = no-focus-steal injection;
        // foreground = activate the target window (EWMH) first, then inject,
        // then restore the prior active window unless the click opened a menu.
        // Mirrors macOS/Windows.
        let fg_budget = foreground_budget(0);
        let result = spawn_blocking_bounded("foreground click", fg_budget, move || -> anyhow::Result<(&'static str, Option<crate::input::ForegroundReport>, Option<PointerRoute>, Option<crate::input::FocusGuardReport>)> {
            if crate::wayland::is_wayland() {
                if !modifiers_for_task.is_empty() {
                    anyhow::bail!(
                        "modified coordinate clicks are unavailable on native Wayland: \
                         the pointer route cannot carry keyboard modifier state"
                    );
                }
                // Vision/pixel click on native Wayland. Mutter drops synthetic
                // virtual-pointer events (the `wayland::click` warp doesn't land),
                // so for a plain left single click resolve the screen pixel to the
                // covering accessible element and fire its action by
                // `element_index` — the coordinate-free path already verified
                // working. (x,y) are screen coords here, matching the frames in
                // `get_window_state`. Miss → fall through to the injection paths.
                if !delivery.is_foreground() && button == 1 && count == 1 {
                    match crate::atspi::perform_action_at_screen_point(pid, xid, output_x, output_y)
                    {
                        Ok(Some(_)) => return Ok(("wayland_atspi", None, None, None)),
                        // Sent and failed: neither another route nor a
                        // foreground retry may click a second time.
                        Err(error) if crate::atspi::input_may_have_landed(&error) => {
                            return Err(error)
                        }
                        _ => {}
                    }
                }
                if crate::wayland::is_inject_mode() {
                    crate::wayland::inject_click(pid, xid, x, y, count as u32, button)?;
                    return Ok(("wayland_cua_compositor", None, None, None));
                }
                if !delivery.is_foreground() {
                    return Ok(("background_unavailable", None, None, None));
                }
                // Native Wayland: focus+raise the target toplevel
                // (foreign-toplevel `activate`), then drive `count` virtual-pointer
                // button events. Wayland injection routes to the compositor focus.
                crate::interaction::with_target_foreground(pid, xid, crate::interaction::session_policy().click, || {
                    crate::wayland::click_focused(aimed, count as u32, button)
                })?;
                return Ok(("wayland_activate", None, None, None));
            }
            // X11 injection. Tiered no-focus-steal delivery (background):
            //   1. Plain left single-click → AT-SPI doAction at that point.
            //   2. Right / middle / double click → real MPX uinput pointer + XI2
            //      shield grab (real Xorg only; skipped on Xvfb/Wayland).
            //   3. Fallback → synthetic XSendEvent.
            // Foreground skips the AT-SPI shortcut and does a real activated pixel
            // click (the agent's escalation when background didn't land).
            let inject = |fg: bool| -> anyhow::Result<(&'static str, Option<PointerRoute>)> {
                if !fg && button == 1 && count == 1 && modifiers_for_task.is_empty() {
                    // The accessible action under the point may open a menu or
                    // a dialog that takes the focus: guard and restore. With a
                    // real pointer available, an entry / spin button / cell
                    // under the point is left to the MPX click below (its
                    // `doAction` would not focus it for a following type_text).
                    // Chromium: an editable's action does not focus it for a
                    // following type, so leave it to the refusal.
                    let real_click_for_focus_roles =
                        chromium_atspi_only || crate::input::real_pointer_input_available();
                    match crate::atspi::perform_action_at_point_in(
                        pid, xid, xi, yi, real_click_for_focus_roles,
                    ) {
                        Ok(Some(hit)) => return Ok(("x11_atspi", Some(PointerRoute::Atspi(hit)))),
                        // A pointer fallback could click twice after a send.
                        Err(error) if crate::atspi::input_may_have_landed(&error) => return Err(error),
                        _ => {}
                    }
                }
                if chromium_atspi_only {
                    return Ok(("background_unavailable_chromium", None));
                }
                if !fg
                    && !crate::input::real_pointer_input_available()
                    && synthetic_pointer_is_dropped(pid)
                {
                    // No accessible actuator covers the point and the only
                    // route left is a synthetic XSendEvent that this toolkit
                    // (GTK3/4 XInput2, LibreOffice VCL) discards. Say so
                    // instead of reporting a click that changed nothing.
                    return Ok(("background_unavailable_pointer", None));
                }
                if fg {
                    // Foreground: the window is already activated. Deliver a REAL
                    // XTest warp+button click. Synthetic XSendEvent button events
                    // are dropped by GTK/Qt/Chromium/Firefox, and the MPX uinput
                    // path needs /dev/uinput, which headless X servers
                    // (Xvfb/Xtigervnc) lack — so neither focuses the clicked
                    // widget. XTest is accepted as real input and gives the
                    // widget keyboard focus, so a following type lands.
                    let (sx, sy) = window_local_to_screen(xid, xi as f64, yi as f64)?;
                    let modifier_refs: Vec<&str> =
                        modifiers_for_task.iter().map(String::as_str).collect();
                    crate::input::send_click_xtest_desktop_with_modifiers(
                        sx.round() as i32,
                        sy.round() as i32,
                        button,
                        count,
                        &modifier_refs,
                    )?;
                    return Ok(("x11_xtest_fg", None));
                }
                if modifiers_for_task.is_empty() {
                    let route = x11_pixel_click_no_focus_steal(
                        &cursor_id_for_task,
                        xid,
                        xi,
                        yi,
                        button,
                        count,
                    )?;
                    return Ok((route.path().unwrap_or("x11_pixel"), Some(route)));
                }
                let modifiers: Vec<_> = modifiers_for_task.iter().map(String::as_str).collect();
                crate::input::send_click_with_modifiers(xid, xi, yi, count, button, &modifiers)?;
                Ok(("x11_pixel", None))
            };
            if delivery.is_foreground() {
                crate::interaction::with_x11_foreground(
                    xid,
                    crate::input::ForegroundOptions::pointer(),
                    crate::interaction::session_policy().click,
                    || inject(true),
                )
                .map(|((path, route), report)| (path, Some(report), route, None))
            } else {
                crate::input::focus_guard::guarded(Some(pid), || inject(false))
                    .map(|((path, route), guard)| (path, None, route, guard))
            }
        })
        .await;
        let mode_label = if delivery.is_foreground() {
            "foreground"
        } else {
            "background"
        };
        if chromium_atspi_only
            && !matches!(
                &result,
                Ok(Ok(("background_unavailable_chromium", _, _, _)))
            )
        {
            if let Some(capture_id) = capture_id_arg.as_deref() {
                // Dispatched (or failed after dispatch): the capture is spent
                // exactly as a plain admission would have spent it.
                let _ = crate::capture_action_frame::admit_window_click(
                    &self.state.capture_service,
                    &args,
                    capture_id,
                    pid,
                    xid,
                    capture_point.0,
                    capture_point.1,
                );
            }
        }
        let outcome = match result {
            Ok(Err(error)) if crate::atspi::input_may_have_landed(&error) => {
                atspi_click_outcome_unknown(
                    &format!("the point ({x:.1}, {y:.1})"),
                    delivery,
                    &error,
                )
            }
            Ok(Ok(("background_unavailable", _, _, _))) => {
                crate::input::delivery::background_unavailable_error(
                    crate::input::delivery::BackgroundUnavailable::FocusedInputOnly,
                )
            }
            Ok(Ok(("background_unavailable_chromium", _, _, _))) => {
                crate::input::delivery::background_unavailable_error(
                    crate::input::delivery::BackgroundUnavailable::ChromiumInput,
                )
            }
            Ok(Ok(("background_unavailable_pointer", _, _, _))) => {
                let mut refusal = crate::input::delivery::background_unavailable_error(
                    crate::input::delivery::BackgroundUnavailable::FocusedInputOnly,
                );
                let hint = "No accessible control covers this point and the toolkit drops \
                     synthetic pointer events, so a background pixel click here would \
                     change nothing. Use get_window_state and click by element_token \
                     (AT-SPI action), or retry with delivery_mode='foreground'.";
                refusal
                    .content
                    .push(cua_driver_core::protocol::Content::text(hint));
                if let Some(structured) = refusal.structured_content.as_mut() {
                    structured["hint"] = json!(hint);
                    structured["path"] = json!("background_unavailable_pointer");
                }
                refusal
            }
            // A pixel/coordinate click is never driver-verifiable (no read-back) —
            // verified:false, effect:"unverifiable"; the caller confirms via
            // screenshot. path reports the rung taken; a foreground click also
            // reports the activation/focus transaction it confirmed first.
            Ok(Ok((path, report, route, guard))) => {
                let mut structured = match &route {
                    Some(route) => route.structured(mode_label),
                    None => json!({
                        "path": path,
                        "verified": false,
                        "effect": "unverifiable",
                        "delivery_mode": mode_label,
                    }),
                };
                if let Some(report) = &report {
                    apply_foreground_report(&mut structured, report);
                }
                let mut suffix = match &route {
                    Some(route) => route.text_suffix(mode_label),
                    None => format!(
                        "(delivery_mode={mode_label}, path={path}); unconfirmed. Check the image."
                    ),
                };
                if let Some(report) = &report {
                    suffix.push_str(&report.focus_note());
                }
                attach_focus_guard(
                    ToolResult::text(format!("Clicked at ({x:.1}, {y:.1}) × {count} {suffix}"))
                        .with_structured(structured),
                    guard.as_ref(),
                )
            }
            Ok(Err(e)) => input_error_result(e),
            Err(e) => ToolResult::error(format!("Task error: {e}")),
        };
        let outcome = attach_focused_cell(outcome, pid).await;
        with_pixel_points(outcome, pixel_screen_point, (xi, yi))
    }
}

#[cfg(test)]
mod click_button_schema_tests {
    use super::ClickTool;
    use cua_driver_core::tool::Tool;

    /// Surface 5: schema must advertise the three canonical button values.
    /// Linux already routed button=middle/right pre-Surface-5; this freezes the
    /// schema shape so the contract can't drift.
    #[test]
    fn schema_advertises_button_enum() {
        let tool = ClickTool {
            state: super::ToolState::new(),
        };
        let d = tool.def();
        let props = d.input_schema.get("properties").expect("properties");
        let button = props.get("button").expect("button field present");
        assert_eq!(button.get("type").and_then(|v| v.as_str()), Some("string"));
        let enum_vals: Vec<&str> = button
            .get("enum")
            .and_then(|v| v.as_array())
            .expect("button.enum present")
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        for need in ["left", "right", "middle"] {
            assert!(enum_vals.contains(&need), "missing {need} in button.enum");
        }
    }
}
