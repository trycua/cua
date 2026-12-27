// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The tools' side of [`crate::wayland::agent_seat`]: which calls go out on a
//! compositor's agent seat, how one is started under its session's lifecycle,
//! and what each outcome says.

use std::sync::Arc;

use cua_driver_core::{
    action_record::{ActionEffect, ActionTransport, ActualDelivery, RequestedDelivery},
    call::Call,
    os_backend::{DeliveryOutcome, Refusal},
};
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
pub(crate) fn refusal(route: DeliveryRoute, detail: impl Into<String>) -> Refusal {
    let detail = detail.into();
    if route == DeliveryRoute::Foreground {
        return refused(
            route,
            json!({"ok": false, "code": "unsupported_operation", "detail": detail}),
        );
    }
    Refusal::other(
        "background_unavailable",
        format!("background_unavailable: {detail}"),
        json!({
            "ok": false, "reason": "unsupported_operation", "detail": detail,
            "route": "synthetic_events", "verified": false, "effect": "refused"
        }),
    )
}

/// Why no foreground input can go out now. Background calls are only routed
/// here while the plugin takes input.
pub(crate) fn foreground_available() -> Result<(), Refusal> {
    if agent_seat::enabled() {
        return Ok(());
    }
    Err(refusal(
        DeliveryRoute::Foreground,
        agent_seat::UNAVAILABLE_DETAIL,
    ))
}

fn sent(route: DeliveryRoute, mode: ActualDelivery, summary: impl Into<String>) -> DeliveryOutcome {
    let (transport, requested) = match route {
        DeliveryRoute::Foreground => (
            ActionTransport::LinuxHyprlandForegroundInput,
            RequestedDelivery::Foreground,
        ),
        DeliveryRoute::Background => (
            ActionTransport::LinuxHyprlandIsolatedInput,
            RequestedDelivery::Background,
        ),
    };
    let mut outcome = DeliveryOutcome::sent(transport, mode, summary);
    outcome.record.requested_delivery = requested;
    outcome
}

fn unavailable(route: DeliveryRoute) -> &'static str {
    match route {
        DeliveryRoute::Foreground => "foreground_unavailable",
        DeliveryRoute::Background => "background_unavailable",
    }
}

/// What a dispatch did, as the tool answers it.
pub(crate) fn reply(
    route: DeliveryRoute,
    result: anyhow::Result<Value>,
) -> Result<DeliveryOutcome, Refusal> {
    const SENT: &str =
        "Dispatched exact-target Hyprland input; application effect is unverifiable.";
    let value = match result {
        Ok(value) => value,
        Err(error) if error.is::<LaneBusy>() => {
            json!({"ok": false, "code": "lane_busy", "detail": error.to_string()})
        }
        Err(error) if error.is::<ActionCancelled>() => {
            json!({"ok": false, "code": "cancelled", "detail": error.to_string()})
        }
        Err(error) => return Err(unknown(route, &error)),
    };
    if value["ok"] != true {
        return Err(refused(route, value));
    }
    Ok(if value["admission"] == "user" {
        let detail = "Admitted by the user's hyprland-apps.txt, not qualified by Cua.";
        sent(route, used(route), format!("{SENT} {detail}")).detail(detail)
    } else {
        sent(route, used(route), SENT)
    })
}

fn used(route: DeliveryRoute) -> ActualDelivery {
    match route {
        DeliveryRoute::Foreground => ActualDelivery::Foreground,
        DeliveryRoute::Background => ActualDelivery::Background,
    }
}

/// How many keys or wheel packets the compositor acknowledged.
fn acknowledged(reply: &Value) -> Option<u32> {
    let count = reply["delivery"]["delivered_count"].as_u64()?;
    u32::try_from(count).ok().filter(|count| *count > 0)
}

/// Input the compositor refused, or stopped after some of it.
fn refused(route: DeliveryRoute, mut value: Value) -> Refusal {
    let text = |field: &str| value[field].as_str().map(str::to_owned);
    let reason = text("code").unwrap_or_else(|| "protocol_error".into());
    let foreground = route == DeliveryRoute::Foreground;
    if foreground && reason == "foreground_partial_unknown" {
        let detail = text("detail")
            .unwrap_or_else(|| "foreground acquisition may have changed focus".into());
        let count = acknowledged(&value).unwrap_or(0);
        return unknown(route, &unknown_dispatch(anyhow::Error::msg(detail), count));
    }
    let detail = text("detail").unwrap_or_else(|| "input refused".into());
    let code = if reason == "stale_geometry" {
        "stale_observation"
    } else {
        unavailable(route)
    };
    if !foreground && reason.starts_with("client_") {
        value["hint"] = json!(
            "This app does not take background pointer or key input on Hyprland's \
             agent seats. Use element_token (accessibility actions), the browser \
             tools for a browser page, or delivery_mode:\"foreground\"."
        );
    }
    value["reason"] = json!(reason);
    value["route"] = json!(if foreground {
        "global_input"
    } else {
        "synthetic_events"
    });
    value["verified"] = json!(false);
    // Keys or wheel packets the compositor acknowledged before the
    // stop stay reported, so a caller does not read them as unsent.
    let partial = acknowledged(&value).filter(|_| value["effect"] == "partial");
    if partial.is_none() {
        value["effect"] = json!("refused");
        if let Some(reply) = value.as_object_mut() {
            reply.remove("delivery");
        }
    }
    let refusal = Refusal::other(code, format!("{code} ({reason}): {detail}"), value);
    match partial {
        Some(count) => refusal.after(
            sent(route, used(route), "")
                .effect(ActionEffect::Partial)
                .counted(count)
                .detail(detail)
                .record,
        ),
        None => refusal,
    }
}

/// The connection ended with input under way: it may have landed.
fn unknown(route: DeliveryRoute, error: &anyhow::Error) -> Refusal {
    let code = unavailable(route);
    let outcome =
        sent(route, ActualDelivery::Unknown, format!("{code}: {error}")).detail(error.to_string());
    let acknowledged = error
        .downcast_ref::<DispatchUnknown>()
        .map(|error| error.acknowledged_phases)
        .filter(|count| *count > 0);
    let outcome = match acknowledged {
        Some(count) => outcome.effect(ActionEffect::Partial).counted(count),
        None => outcome,
    };
    outcome
        .lost()
        .with("ok", false)
        .with("code", code)
        .with("reason", "transport_or_protocol_error")
        .with("detail", error.to_string())
}

/// Run `work` under the calling session's admitted lifecycle.
pub(crate) fn spawn(
    call: &Call,
    route: DeliveryRoute,
    work: impl FnOnce(ActionCancellation) -> anyhow::Result<Value> + Send + 'static,
) -> Result<(CancelOnDrop, JoinHandle<anyhow::Result<Value>>), Refusal> {
    use cua_driver_core::session;
    if route == DeliveryRoute::Foreground {
        foreground_available()?;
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
) -> Result<DeliveryOutcome, Refusal> {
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
) -> Result<DeliveryOutcome, Refusal> {
    let owner = call.named_cursor().map(str::to_owned);
    let (_cancellation, dispatch) = spawn(call, route, move |cancellation| {
        agent_seat::execute(owner, (pid, xid), input()?, route, None, cancellation)
    })?;
    finished(route, dispatch.await, false)
}

pub(crate) async fn send_action(
    call: &Call,
    pid: u32,
    xid: u64,
    route: DeliveryRoute,
    action: Action,
) -> Result<DeliveryOutcome, Refusal> {
    send(call, pid, xid, route, move || Ok(action.into())).await
}

/// The key press `key` names, which may itself be a `+` chord.
pub(crate) fn chord(key: String, mut modifiers: Vec<String>) -> Result<Action, Refusal> {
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
) -> Result<(), Refusal> {
    const ROUTE: DeliveryRoute = DeliveryRoute::Foreground;
    foreground_available()?;
    if let Some((x, y)) = pixel {
        return focus_by_pixel(state, pid, Some(xid), (x, y), true, call).await;
    }
    if let Some(element) = element {
        send_action(call, pid, xid, ROUTE, Action::Activate).await?;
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

    use DeliveryRoute::{Background, Foreground};

    fn refuse(route: DeliveryRoute, value: Value) -> Refusal {
        reply(route, Ok(value)).unwrap_err()
    }

    /// The action result the recording keeps of input that went out before
    /// an error.
    fn went_out(refusal: &Refusal) -> Option<Value> {
        let Refusal::Blocked { record, .. } = refusal else {
            panic!("expected fields, got {refusal:?}");
        };
        let public = record.as_ref()?.public_result().unwrap();
        public.validate_invariants().unwrap();
        Some(serde_json::to_value(public).unwrap())
    }

    #[test]
    fn a_user_admitted_dispatch_says_the_user_qualified_it() {
        let user = reply(Background, Ok(json!({"ok": true, "admission": "user"}))).unwrap();
        assert!(user.summary.contains("not qualified by Cua"));
        assert!(user.record.detail.unwrap().contains("hyprland-apps.txt"));
        let driver = reply(Background, Ok(json!({"ok": true}))).unwrap();
        assert!(driver.record.detail.is_none());
    }

    #[test]
    fn background_client_refusals_name_the_alternatives() {
        for code in ["client_not_bound", "client_xwayland", "client_unattested"] {
            let refusal = refuse(Background, json!({"ok":false,"code":code,"detail":code}));
            assert_eq!(refusal.code(), Some("background_unavailable"));
            assert_eq!(refusal.fields()["reason"], code);
            let hint = refusal.fields()["hint"].as_str().unwrap();
            assert!(hint.contains("element_token"));
        }
        for (route, code) in [
            (Foreground, "client_not_bound"),
            (Background, "primary_target_busy"),
        ] {
            let refusal = refuse(route, json!({"ok":false,"code":code,"detail":code}));
            assert!(refusal.fields()["hint"].is_null());
        }
    }

    #[test]
    fn isolated_hyprland_refused_partial_and_unknown_outcomes_stay_distinct() {
        let busy = reply(Background, Err(LaneBusy.into())).unwrap_err();
        let stale = |route, code| refuse(route, json!({"ok":false,"code":code,"detail":code}));
        for (refusal, code, reason) in [
            (busy, "background_unavailable", "lane_busy"),
            (
                stale(Background, "stale_target"),
                "background_unavailable",
                "stale_target",
            ),
            (
                stale(Background, "stale_geometry"),
                "stale_observation",
                "stale_geometry",
            ),
            (
                stale(Foreground, "stale_geometry"),
                "stale_observation",
                "stale_geometry",
            ),
        ] {
            assert_eq!(refusal.code(), Some(code));
            assert_eq!(refusal.fields()["reason"], reason);
            assert_eq!(refusal.fields()["effect"], "refused");
            assert!(refusal.fields().get("delivery").is_none());
            assert_eq!(went_out(&refusal), None);
        }

        // Text interrupted after three keys: those keys landed, so the result is
        // partial with its count, never a refusal that reads as "nothing sent".
        let typed = refuse(
            Background,
            json!({
                "ok": false, "code": "text_interrupted", "detail": "lane lost",
                "effect": "partial", "delivery": {"mode": "background", "delivered_count": 3}
            }),
        );
        assert!(typed.fields().get("escalation").is_none());
        for result in [typed.fields().clone(), went_out(&typed).unwrap()] {
            assert_eq!(result["effect"], "partial");
            assert_eq!(
                result["delivery"],
                json!({"mode": "background", "delivered_count": 3})
            );
        }

        for (error, effect, delivery) in [
            (
                anyhow::anyhow!("connection lost"),
                "unverifiable",
                json!({"mode": "unknown"}),
            ),
            (
                unknown_dispatch(anyhow::anyhow!("connection lost"), 1),
                "partial",
                json!({"mode": "unknown", "delivered_count": 1}),
            ),
        ] {
            let lost = reply(Background, Err(error)).unwrap_err();
            assert_eq!(lost.fields()["reason"], "transport_or_protocol_error");
            for result in [lost.fields().clone(), went_out(&lost).unwrap()] {
                assert_eq!(result["effect"], effect);
                assert_eq!(result["delivery"], delivery);
            }
        }
    }

    #[test]
    fn experimental_pending_grant_is_an_error_with_operator_context() {
        let refusal = refuse(
            Background,
            json!({
                "ok": false, "code": "permission_required", "detail": "external approval pending",
                "epoch": "epoch", "challenge": "challenge", "target": "target", "revision": 3
            }),
        );
        let value = refusal.fields();
        assert_eq!(value["code"], "background_unavailable");
        assert_eq!(value["reason"], "permission_required");
        assert_eq!(value["challenge"], "challenge");
        assert_eq!(value["target"], "target");
        assert_eq!(value["revision"], 3);
        assert_eq!(value["verified"], false);
    }

    #[test]
    fn a_dispatch_reports_its_route_and_claims_no_application_success() {
        for (route, transport, published, mode) in [
            (
                Background,
                ActionTransport::LinuxHyprlandIsolatedInput,
                "synthetic_events",
                "background",
            ),
            (
                Foreground,
                ActionTransport::LinuxHyprlandForegroundInput,
                "global_input",
                "foreground",
            ),
        ] {
            let record = reply(route, Ok(json!({"ok": true}))).unwrap().record;
            assert_eq!(record.transport, transport);
            let public = record.public_result().unwrap();
            public.validate_invariants().unwrap();
            let value = serde_json::to_value(public).unwrap();
            assert_eq!(value["route"], published);
            assert_eq!(value["effect"], "unverifiable");
            assert_eq!(value["delivery"], json!({"mode": mode}));
        }
        for outcome in [
            Err(unknown_dispatch(anyhow::anyhow!("lost"), 2)),
            Ok(json!({"ok":false,"code":"foreground_partial_unknown","detail":"focus changed"})),
        ] {
            let unknown = went_out(&reply(Foreground, outcome).unwrap_err()).unwrap();
            assert_eq!(unknown["delivery"]["mode"], "unknown");
            assert_ne!(unknown["effect"], "refused");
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
