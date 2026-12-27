// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The tools' side of [`crate::wayland::agent_seat`]: which calls go out on a
//! compositor's agent seat, how one is started under its session's lifecycle,
//! and what each outcome says.

use super::agent_seat::{
    self, unknown_dispatch, Action, ActionCancellation, ActionCancelled, CancelOnDrop,
    DeliveryRoute, DispatchUnknown, Input, LaneBusy,
};
use crate::{
    atspi::TokenElement,
    input::{delivery::DeliveryMode, Request},
    os::{backend::Native, element::focus_by_pixel, reach::is_modifier},
};
use cua_driver_core::{
    action_record::{ActionEffect, ActionTransport, ActualDelivery, RequestedDelivery},
    call::Call,
    desktop_state::spawn_blocking,
    os_backend::{DeliveryOutcome, InputFault, NoBackground, Refusal, SeatReply},
};
use serde_json::{json, Value};
use tokio::task::{JoinError, JoinHandle};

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
    match route {
        DeliveryRoute::Foreground => InputFault::Seat(SeatReply {
            foreground: true,
            reason: "unsupported_operation".into(),
            detail,
            acknowledged: None,
            unknown: false,
        })
        .into(),
        DeliveryRoute::Background => NoBackground::Seat { detail }.into(),
    }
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

fn sent(route: DeliveryRoute) -> DeliveryOutcome {
    let (transport, mode, requested) = match route {
        DeliveryRoute::Foreground => (
            ActionTransport::LinuxHyprlandForegroundInput,
            ActualDelivery::Foreground,
            RequestedDelivery::Foreground,
        ),
        DeliveryRoute::Background => (
            ActionTransport::LinuxHyprlandIsolatedInput,
            ActualDelivery::Background,
            RequestedDelivery::Background,
        ),
    };
    let mut outcome = DeliveryOutcome::sent(transport, mode);
    outcome.record.requested_delivery = requested;
    outcome
}

/// What a dispatch did, as the tool answers it.
pub(crate) fn reply(
    route: DeliveryRoute,
    result: anyhow::Result<Value>,
) -> Result<DeliveryOutcome, Refusal> {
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
        return Err(refused(route, &value));
    }
    Ok(if value["admission"] == "user" {
        sent(route).detail("Admitted by the user's hyprland-apps.txt, not qualified by Cua.")
    } else {
        sent(route)
    })
}

/// How many keys or wheel packets the compositor acknowledged.
fn acknowledged(reply: &Value) -> Option<u32> {
    let count = reply["delivery"]["delivered_count"].as_u64()?;
    u32::try_from(count).ok().filter(|count| *count > 0)
}

/// What the operator needs to answer a pending permission request.
fn pending_grant(reply: &Value) -> String {
    let named = ["epoch", "challenge", "target", "revision"].map(|field| match &reply[field] {
        Value::Null => None,
        Value::String(text) => Some(format!("{field}: {text}")),
        value => Some(format!("{field}: {value}")),
    });
    let named: Vec<_> = named.into_iter().flatten().collect();
    if named.is_empty() {
        String::new()
    } else {
        format!(" ({})", named.join(", "))
    }
}

/// Input the compositor refused, or stopped after some of it.
fn refused(route: DeliveryRoute, value: &Value) -> Refusal {
    let text = |field: &str| value[field].as_str().map(str::to_owned);
    let reason = text("code").unwrap_or_else(|| "protocol_error".into());
    let foreground = route == DeliveryRoute::Foreground;
    if foreground && reason == "foreground_partial_unknown" {
        let detail = text("detail")
            .unwrap_or_else(|| "foreground acquisition may have changed focus".into());
        let count = acknowledged(value).unwrap_or(0);
        return unknown(route, &unknown_dispatch(anyhow::Error::msg(detail), count));
    }
    let detail = text("detail").unwrap_or_else(|| "input refused".into()) + &pending_grant(value);
    // Keys or wheel packets the compositor acknowledged before the
    // stop stay reported, so a caller does not read them as unsent.
    let partial = acknowledged(value).filter(|_| value["effect"] == "partial");
    let record = partial.map(|count| {
        let sent = sent(route).effect(ActionEffect::Partial).counted(count);
        sent.detail(detail.clone()).record
    });
    let refusal: Refusal = InputFault::Seat(SeatReply {
        foreground,
        reason,
        detail,
        acknowledged: partial,
        unknown: false,
    })
    .into();
    match record {
        Some(record) => refusal.after(record),
        None => refusal,
    }
}

/// The connection ended with input under way: it may have landed.
fn unknown(route: DeliveryRoute, error: &anyhow::Error) -> Refusal {
    let acknowledged = error
        .downcast_ref::<DispatchUnknown>()
        .map(|error| error.acknowledged_phases)
        .filter(|count| *count > 0);
    let mut outcome = sent(route).detail(error.to_string());
    outcome.record.actual_delivery = Some(ActualDelivery::Unknown);
    if let Some(count) = acknowledged {
        outcome = outcome.effect(ActionEffect::Partial).counted(count);
    }
    let refusal: Refusal = InputFault::Seat(SeatReply {
        foreground: route == DeliveryRoute::Foreground,
        reason: "transport_or_protocol_error".into(),
        detail: error.to_string(),
        acknowledged,
        unknown: true,
    })
    .into();
    refusal.after(outcome.record)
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
    let dispatch = spawn_blocking(move || {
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
    os: &Native,
    call: &Call,
    pid: u32,
    xid: u64,
    element: Option<TokenElement>,
    pixel: Option<(f64, f64)>,
) -> Result<(), Refusal> {
    const ROUTE: DeliveryRoute = DeliveryRoute::Foreground;
    foreground_available()?;
    if let Some(point) = pixel {
        return focus_by_pixel(os, pid, xid, point, call).await;
    }
    if let Some(element) = element {
        send_action(call, pid, xid, ROUTE, Action::Activate).await?;
        let focus = move || crate::atspi::focus_token(Request::default(), &element);
        if !matches!(spawn_blocking(focus).await, Ok(Ok(true))) {
            return Err(refusal(ROUTE, "AT-SPI child focus failed"));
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

    fn refuse(route: DeliveryRoute, value: Value) -> SeatReply {
        seat(&reply(route, Ok(value)).unwrap_err()).clone()
    }

    fn seat(refusal: &Refusal) -> &SeatReply {
        match refusal.fault() {
            Some(InputFault::Seat(reply)) => reply,
            other => panic!("expected a seat's reply, got {other:?}"),
        }
    }

    /// The action result the recording keeps of input that went out before
    /// an error.
    fn went_out(refusal: &Refusal) -> Option<Value> {
        let Refusal::Input(blocked) = refusal else {
            panic!("expected refused input, got {refusal:?}");
        };
        let public = blocked.sent.as_ref()?.public_result().unwrap();
        public.validate_invariants().unwrap();
        Some(serde_json::to_value(public).unwrap())
    }

    #[test]
    fn a_user_admitted_dispatch_says_the_user_qualified_it() {
        let user = reply(Background, Ok(json!({"ok": true, "admission": "user"}))).unwrap();
        let detail = user.record.detail.unwrap();
        assert!(detail.contains("hyprland-apps.txt") && detail.contains("not qualified by Cua"));
        let driver = reply(Background, Ok(json!({"ok": true}))).unwrap();
        assert!(driver.record.detail.is_none());
    }

    #[test]
    fn refused_partial_and_unknown_dispatches_stay_distinct() {
        let busy = reply(Background, Err(LaneBusy.into())).unwrap_err();
        assert_eq!(seat(&busy).reason, "lane_busy");
        assert!(went_out(&busy).is_none());
        for route in [Background, Foreground] {
            let stale = refuse(
                route,
                json!({"ok":false,"code":"stale_geometry","detail":"moved"}),
            );
            assert_eq!(
                (stale.reason.as_str(), stale.detail.as_str()),
                ("stale_geometry", "moved")
            );
            assert!(!stale.unknown && stale.acknowledged.is_none());
        }

        // Text interrupted after three keys: those keys landed, so the result is
        // partial with its count, never a refusal that reads as "nothing sent".
        let typed = json!({
            "ok": false, "code": "text_interrupted", "detail": "lane lost",
            "effect": "partial", "delivery": {"mode": "background", "delivered_count": 3}
        });
        let typed = reply(Background, Ok(typed)).unwrap_err();
        assert_eq!(seat(&typed).acknowledged, Some(3));
        let landed = went_out(&typed).unwrap();
        assert_eq!(landed["effect"], "partial");
        assert_eq!(
            landed["delivery"],
            json!({"mode": "background", "delivered_count": 3})
        );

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
            assert_eq!(seat(&lost).reason, "transport_or_protocol_error");
            assert!(seat(&lost).unknown);
            let lost = went_out(&lost).unwrap();
            assert_eq!(lost["effect"], effect);
            assert_eq!(lost["delivery"], delivery);
        }
    }

    #[test]
    fn a_pending_grant_keeps_the_operators_context() {
        let pending = refuse(
            Background,
            json!({
                "ok": false, "code": "permission_required", "detail": "external approval pending",
                "epoch": "e1", "challenge": "c2", "target": "t3", "revision": 3
            }),
        );
        assert_eq!(pending.reason, "permission_required");
        assert_eq!(
            pending.detail,
            "external approval pending (epoch: e1, challenge: c2, target: t3, revision: 3)"
        );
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
