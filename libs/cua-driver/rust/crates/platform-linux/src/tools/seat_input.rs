// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The tools' side of [`crate::wayland::agent_seat`]: which calls go out on a
//! compositor's agent seat, how one is started under its session's lifecycle,
//! and what each outcome says.

use std::sync::Arc;

use cua_driver_core::{call::Call, protocol::ToolResult};
use serde_json::{json, Value};
use tokio::task::{JoinError, JoinHandle};

use super::impl_::{focus_by_pixel, is_modifier, ToolState};
use crate::input::delivery::DeliveryMode;
use crate::wayland::agent_seat::{
    self, unknown_dispatch, Action, ActionCancellation, ActionCancelled, CancelOnDrop,
    DeliveryRoute, DispatchUnknown, Input, LaneBusy,
};

/// The seat `delivery` goes out on, or `None` where this session has no agent
/// seats and the generic routes apply.
pub(crate) fn route(delivery: DeliveryMode) -> Option<DeliveryRoute> {
    if delivery.is_foreground() {
        agent_seat::serves_session().then_some(DeliveryRoute::Foreground)
    } else {
        agent_seat::enabled().then_some(DeliveryRoute::Background)
    }
}

/// A request this route cannot carry. Nothing was sent.
pub(crate) fn refusal(route: DeliveryRoute, detail: impl Into<String>) -> ToolResult {
    let detail = detail.into();
    if route == DeliveryRoute::Foreground {
        return reply(
            route,
            Ok(json!({"ok": false, "code": "unsupported_operation", "detail": detail})),
        );
    }
    ToolResult::error(format!("background_unavailable: {detail}")).with_structured(json!({
        "ok": false, "code": "background_unavailable", "reason": "unsupported_operation",
        "detail": detail, "route": "synthetic_events", "verified": false, "effect": "refused"
    }))
}

/// Why no foreground input can go out now. Background calls are only routed
/// here while the plugin takes input.
pub(crate) fn foreground_unavailable() -> Option<ToolResult> {
    (!agent_seat::enabled()).then(|| {
        refusal(
            DeliveryRoute::Foreground,
            "production Hyprland input plugin is unavailable",
        )
    })
}

/// What a dispatch did, as the tool answers it.
pub(crate) fn reply(route: DeliveryRoute, result: anyhow::Result<Value>) -> ToolResult {
    use cua_driver_core::action_record::{
        ActionEffect, ActionExecutionRecord, ActionTransport, ActualDelivery, RequestedDelivery,
    };
    let foreground = route == DeliveryRoute::Foreground;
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
                return reply(
                    route,
                    Err(unknown_dispatch(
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
        Err(error) if error.is::<LaneBusy>() || error.is::<ActionCancelled>() => {
            let code = if error.is::<LaneBusy>() {
                "lane_busy"
            } else {
                "cancelled"
            };
            reply(
                route,
                Ok(json!({"ok": false, "code": code, "detail": error.to_string()})),
            )
        }
        Err(error) => {
            let count = error
                .downcast_ref::<DispatchUnknown>()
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

/// Run `work` under the calling session's admitted lifecycle.
pub(crate) fn spawn(
    call: &Call,
    route: DeliveryRoute,
    work: impl FnOnce(ActionCancellation) -> anyhow::Result<Value> + Send + 'static,
) -> Result<(CancelOnDrop, JoinHandle<anyhow::Result<Value>>), ToolResult> {
    use cua_driver_core::session;
    if route == DeliveryRoute::Foreground {
        if let Some(refusal) = foreground_unavailable() {
            return Err(refusal);
        }
    }
    let refused = |detail: &str| match route {
        DeliveryRoute::Foreground => refusal(route, "authenticated admitted lifecycle required"),
        DeliveryRoute::Background => refusal(route, detail),
    };
    let owner = call
        .named_cursor()
        .map(str::to_owned)
        .ok_or_else(|| refused("authenticated lifecycle required"))?;
    let transport_owner = call.transport().unwrap_or(&owner);
    let snapshot = session::session_snapshot(&owner, transport_owner, std::time::Duration::ZERO)
        .ok_or_else(|| refused("admitted lifecycle required"))?;
    // Retain admission before spawning: aborting the async caller must not
    // complete session teardown while its native worker still owns input.
    let lifecycle = session::begin_session_dispatch(
        &owner,
        snapshot.public_label.as_deref(),
        transport_owner,
        snapshot.implicit,
        snapshot.transport,
        snapshot.client_kind,
    )
    .map_err(|refusal| refused(refusal.message()))?;
    let (guard, cancellation) = ActionCancellation::invocation();
    let dispatch = cua_driver_core::desktop_state::spawn_blocking(move || {
        let _lifecycle = lifecycle;
        work(cancellation)
    });
    Ok((guard, dispatch))
}

/// The answer once the worker is done. A worker that died after `acknowledged`
/// may have left a drag's button down.
pub(crate) fn finished(
    route: DeliveryRoute,
    result: Result<anyhow::Result<Value>, JoinError>,
    acknowledged: bool,
) -> ToolResult {
    reply(
        route,
        result.unwrap_or_else(|error| Err(unknown_dispatch(error.into(), u32::from(acknowledged)))),
    )
}

/// Send what `input` makes to window `xid` of `pid`. It runs in the worker, so
/// it may ask the app where an element is now.
pub(crate) async fn send(
    call: &Call,
    pid: u32,
    xid: u64,
    route: DeliveryRoute,
    input: impl FnOnce() -> anyhow::Result<Input> + Send + 'static,
) -> ToolResult {
    let owner = call.named_cursor().map(str::to_owned);
    let (_cancellation, dispatch) = match spawn(call, route, move |cancellation| {
        agent_seat::execute(owner, (pid, xid), input()?, route, None, cancellation)
    }) {
        Ok(dispatch) => dispatch,
        Err(refusal) => return refusal,
    };
    finished(route, dispatch.await, false)
}

pub(crate) async fn send_action(
    call: &Call,
    pid: u32,
    xid: u64,
    route: DeliveryRoute,
    action: Action,
) -> ToolResult {
    send(call, pid, xid, route, move || Ok(action.into())).await
}

/// The key press `key` names, which may itself be a `+` chord.
pub(crate) fn chord(key: String, mut modifiers: Vec<String>) -> Result<Action, ToolResult> {
    let parts: Vec<&str> = key.split('+').collect();
    let key = if parts.len() > 1 && key != "+" {
        if parts[..parts.len() - 1]
            .iter()
            .any(|part| !is_modifier(part))
            || parts.last() == Some(&"")
        {
            return Err(refusal(
                DeliveryRoute::Foreground,
                "invalid modified key chord",
            ));
        }
        modifiers.extend(
            parts[..parts.len() - 1]
                .iter()
                .map(|part| part.to_lowercase()),
        );
        parts.last().unwrap().to_string()
    } else {
        key
    };
    Ok(Action::Key { key, modifiers })
}

/// Put keyboard focus on the element or point keys are for, before they go out
/// on the primary seat.
pub(crate) async fn focus(
    state: &Arc<ToolState>,
    call: &Call,
    pid: u32,
    xid: u64,
    element: Option<crate::atspi::TokenElement>,
    pixel: Option<(f64, f64)>,
) -> Result<(), ToolResult> {
    const ROUTE: DeliveryRoute = DeliveryRoute::Foreground;
    if let Some(refusal) = foreground_unavailable() {
        return Err(refusal);
    }
    if let Some((x, y)) = pixel {
        return focus_by_pixel(state, pid, Some(xid), (x, y), true, call).await;
    }
    if let Some(element) = element {
        let activation = send_action(call, pid, xid, ROUTE, Action::Activate).await;
        if activation.is_error == Some(true) {
            return Err(activation);
        }
        match tokio::task::spawn_blocking(move || {
            crate::atspi::focus_token(crate::input::Request::default(), pid, &element)
        })
        .await
        {
            Ok(Ok(true)) => {}
            _ => return Err(refusal(ROUTE, "AT-SPI child focus failed")),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn isolated_worker_retains_lifecycle_until_native_work_exits() {
        use cua_driver_core::session::{self, SessionClientKind, SessionTransport};
        let sid = "isolated-worker-lifecycle-test";
        let owner = "isolated-worker-transport-test";
        let caller = session::begin_session_dispatch(
            sid,
            None,
            owner,
            true,
            SessionTransport::McpStdio,
            SessionClientKind::Mcp,
        )
        .unwrap();
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        let (cancellation, dispatch) = spawn(
            &Call::parse(&json!({"_session_id":sid,"_transport_session_id":owner})),
            DeliveryRoute::Background,
            move |_| {
                started.send(()).unwrap();
                released.recv().unwrap();
                Ok(json!({"ok":true}))
            },
        )
        .unwrap();
        ready.await.unwrap();
        drop(cancellation);
        drop(caller);
        assert!(session::end_session_for_owner(sid, owner));
        assert!(session::is_session_ending(sid));
        assert!(!session::is_session_ended(sid));
        release.send(()).unwrap();
        dispatch.await.unwrap().unwrap();
        assert!(session::is_session_ended(sid));
    }

    #[test]
    fn a_user_admitted_dispatch_says_the_user_qualified_it() {
        let user = reply(
            DeliveryRoute::Background,
            Ok(json!({"ok": true, "admission": "user"})),
        );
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
        let driver = reply(DeliveryRoute::Background, Ok(json!({"ok": true})));
        assert!(driver.structured_content.is_none());
        assert!(driver.action_record.unwrap().detail.is_none());
    }

    #[test]
    fn background_client_refusals_name_the_alternatives() {
        for code in ["client_not_bound", "client_xwayland", "client_unattested"] {
            let result = reply(
                DeliveryRoute::Background,
                Ok(json!({"ok":false,"code":code,"detail":code})),
            );
            let value = result.structured_content.as_ref().unwrap();
            assert_eq!(value["code"], "background_unavailable");
            assert_eq!(value["reason"], code);
            assert!(value["hint"].as_str().unwrap().contains("element_token"));
        }
        let foreground = reply(
            DeliveryRoute::Foreground,
            Ok(json!({"ok":false,"code":"client_not_bound","detail":"client_not_bound"})),
        );
        assert!(foreground.structured_content.as_ref().unwrap()["hint"].is_null());
        let other = reply(
            DeliveryRoute::Background,
            Ok(json!({"ok":false,"code":"primary_target_busy","detail":"primary_target_busy"})),
        );
        assert!(other.structured_content.as_ref().unwrap()["hint"].is_null());
    }

    #[test]
    fn isolated_hyprland_refused_partial_and_unknown_outcomes_stay_distinct() {
        let busy = reply(DeliveryRoute::Background, Err(LaneBusy.into()));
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

        let refused = reply(
            DeliveryRoute::Background,
            Ok(json!({"ok":false,"code":"stale_target","detail":"stale_target"})),
        );
        assert_eq!(
            refused.structured_content.as_ref().unwrap()["effect"],
            "refused"
        );
        let public = refused.action_record.unwrap().public_result().unwrap();
        assert!(public.delivery.is_none());
        public.validate_invariants().unwrap();

        for route in [DeliveryRoute::Background, DeliveryRoute::Foreground] {
            let stale = reply(
                route,
                Ok(json!({"ok":false,"code":"stale_geometry","detail":"stale_geometry"})),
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

        let partial = reply(
            DeliveryRoute::Background,
            Ok(json!({"ok":false,"code":"cancelled","detail":"cancelled",
            "effect":"partial","delivery":{"mode":"background","delivered_count":1}})),
        );
        let public = partial.action_record.unwrap().public_result().unwrap();
        assert_eq!(public.effect, cua_driver_contract::ActionEffect::Partial);
        assert_eq!(public.delivery.unwrap().delivered_count, Some(1));

        // Text interrupted after three keys: those keys landed, so the result is
        // partial with its count, never a refusal that reads as "nothing sent".
        let typed = reply(
            DeliveryRoute::Background,
            Ok(json!({
                "ok": false, "code": "text_interrupted", "detail": "lane lost",
                "effect": "partial", "delivery": {"mode": "background", "delivered_count": 3}
            })),
        );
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

        let unknown = reply(
            DeliveryRoute::Background,
            Err(anyhow::anyhow!("connection lost")),
        );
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

        let unknown_after_start = reply(
            DeliveryRoute::Background,
            Err(unknown_dispatch(anyhow::anyhow!("connection lost"), 1)),
        );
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

    #[test]
    fn experimental_pending_grant_is_an_error_with_operator_context() {
        let result = reply(
            DeliveryRoute::Background,
            Ok(json!({
                "ok": false, "code": "permission_required", "detail": "external approval pending",
                "epoch": "epoch", "challenge": "challenge", "target": "target", "revision": 3
            })),
        );
        assert_eq!(result.is_error, Some(true));
        let value = result.structured_content.unwrap();
        assert_eq!(value["code"], "background_unavailable");
        assert_eq!(value["reason"], "permission_required");
        assert_eq!(value["challenge"], "challenge");
        assert_eq!(value["target"], "target");
        assert_eq!(value["revision"], 3);
        assert_eq!(value["verified"], false);
    }

    #[test]
    fn experimental_dispatch_does_not_claim_application_success() {
        let result = reply(
            DeliveryRoute::Background,
            Ok(json!({
                "ok": true, "effect": "unverifiable", "route": "synthetic_events"
            })),
        );
        assert_ne!(result.is_error, Some(true));
        let public = result.action_record.unwrap().public_result().unwrap();
        public.validate_invariants().unwrap();
        let value = serde_json::to_value(public).unwrap();
        assert_eq!(value["effect"], "unverifiable");
        assert_eq!(value["route"], "synthetic_events");
        assert!(value.get("verified").is_none());
    }

    #[test]
    fn foreground_hyprland_reports_foreground_and_preserves_partial_progress() {
        use cua_driver_core::action_record::{ActionTransport, RequestedDelivery};
        for (outcome, expected_effect, count) in [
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
            let result = reply(DeliveryRoute::Foreground, Ok(outcome));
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
        for outcome in [
            Err(unknown_dispatch(anyhow::anyhow!("lost"), 2)),
            Ok(json!({"ok":false,"code":"foreground_partial_unknown","detail":"focus changed"})),
        ] {
            let unknown = reply(DeliveryRoute::Foreground, outcome);
            let value =
                serde_json::to_value(unknown.action_record.unwrap().public_result().unwrap())
                    .unwrap();
            assert_eq!(value["delivery"]["mode"], "unknown");
            assert_ne!(value["effect"], "refused");
        }
    }

    #[test]
    fn foreground_hyprland_chords_preserve_all_modifiers() {
        let action = chord("Ctrl+Shift+H".into(), vec!["alt".into()]).unwrap();
        match action {
            Action::Key { key, modifiers } => {
                assert_eq!(key, "H");
                assert_eq!(modifiers, ["alt", "ctrl", "shift"]);
            }
            _ => panic!("expected a key chord"),
        }
        assert!(chord("bogus+H".into(), vec![]).is_err());
    }
}
