// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Internal, non-wire representation of what an action actually did.
//!
//! The record deliberately has no serde derives: it is the driver's source of
//! truth, not a protocol contract. [`ActionExecutionRecord::public_result`]
//! publishes its outcome and [`ActionExecutionRecord::debug_json`] records it.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub use cua_driver_contract::{
    is_action_result_tool as is_action_tool, ActionDeliveryMode as ActualDelivery, ActionEffect,
    ActionRoute,
};

/// The delivery mode requested by the caller.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestedDelivery {
    Background,
    Foreground,
    NotApplicable,
}

/// A concrete action transport known to the driver.
///
/// Keep this exhaustive rather than accepting arbitrary strings so a new
/// actuator must choose both its internal identity and published route.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionTransport {
    AgentCursorOverlay,
    MacosAxAction,
    MacosAxValue,
    MacosAxWindowFrame,
    MacosCgEventPid,
    MacosCgEventHid,
    /// An Apple Event to the target app's scripting interface (Finder
    /// rename, a document save), which never activates the app.
    MacosAppleEvent,
    WindowsUiaInvoke,
    WindowsUiaToggle,
    WindowsUiaSelection,
    WindowsUiaExpandCollapse,
    WindowsUiaValue,
    WindowsUiaRangeValue,
    WindowsUiaScroll,
    WindowsMsaaAction,
    WindowsPostMessage,
    WindowsTargetedInjection,
    WindowsSendInput,
    WindowsSetCursorPos,
    WindowsSetWindowPos,
    LinuxAtSpiAction,
    LinuxAtSpiValue,
    LinuxPty,
    LinuxXSendEvent,
    LinuxXTest,
    /// X11 XInput2 MPX virtual master pointer/keyboard fed by a uinput slave:
    /// real (non-synthetic) events aimed at one window without touching the
    /// user's core focus or pointer.
    LinuxX11MpxUinput,
    LinuxLibei,
    LinuxWaylandVirtualPointer,
    LinuxCuaCompositorInject,
    LinuxHyprlandIsolatedInput,
    LinuxHyprlandForegroundInput,
    LinuxX11ConfigureWindow,
    BrowserCdpInputMouse,
}

impl ActionTransport {
    pub const fn route(self) -> ActionRoute {
        match self {
            Self::MacosAxAction
            | Self::MacosAxValue
            | Self::MacosAxWindowFrame
            | Self::WindowsUiaInvoke
            | Self::WindowsUiaToggle
            | Self::WindowsUiaSelection
            | Self::WindowsUiaExpandCollapse
            | Self::WindowsUiaValue
            | Self::WindowsUiaRangeValue
            | Self::WindowsUiaScroll
            | Self::WindowsMsaaAction
            | Self::LinuxAtSpiAction
            | Self::LinuxAtSpiValue => ActionRoute::Accessibility,
            Self::AgentCursorOverlay
            | Self::MacosCgEventPid
            | Self::WindowsPostMessage
            | Self::LinuxPty
            | Self::LinuxXSendEvent
            | Self::LinuxHyprlandIsolatedInput => ActionRoute::SyntheticEvents,
            Self::MacosCgEventHid
            | Self::WindowsTargetedInjection
            | Self::WindowsSendInput
            | Self::WindowsSetCursorPos
            | Self::LinuxXTest
            | Self::LinuxX11MpxUinput
            | Self::LinuxLibei
            | Self::LinuxWaylandVirtualPointer
            | Self::LinuxHyprlandForegroundInput
            | Self::LinuxCuaCompositorInject => ActionRoute::GlobalInput,
            Self::WindowsSetWindowPos | Self::LinuxX11ConfigureWindow | Self::MacosAppleEvent => {
                ActionRoute::SystemApi
            }
            Self::BrowserCdpInputMouse => ActionRoute::TrustedInput,
        }
    }
}

/// Evidence supporting an action effect, intentionally without request data.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActionEvidence {
    pub kind: EvidenceKind,
    pub detail: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceKind {
    AccessibilityReadback,
    BrowserReadback,
    ValueReadback,
    WindowChange,
    NativeApiResult,
    ScreenshotComparison,
    EventReceipt,
    OperatorObservation,
}

impl EvidenceKind {
    /// The published kind, or `None` for evidence that stays internal.
    fn published(self) -> Option<cua_driver_contract::ActionEvidenceKind> {
        use cua_driver_contract::ActionEvidenceKind;
        match self {
            Self::AccessibilityReadback | Self::BrowserReadback | Self::ValueReadback => {
                Some(ActionEvidenceKind::ValueReadback)
            }
            Self::WindowChange => Some(ActionEvidenceKind::WindowChange),
            Self::NativeApiResult
            | Self::ScreenshotComparison
            | Self::EventReceipt
            | Self::OperatorObservation => None,
        }
    }
}

/// A failed or superseded transport attempt.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActionAttempt {
    pub transport: ActionTransport,
    pub delivery: ActualDelivery,
    pub detail: Option<String>,
}

/// A deliberate transition between transports.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActionFallback {
    pub from: ActionTransport,
    pub to: ActionTransport,
    pub reason: String,
}

/// The way on that a producer recommends after an action.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActionEscalation {
    pub kind: EscalationKind,
    pub detail: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EscalationKind {
    RetryWithPixelTarget,
    RetryWithPageAction,
    PrepareSession,
    RetryWithForegroundDelivery,
}

/// Why a refused action sent no input, in the words the caller can act on.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActionRefusal {
    pub code: String,
    pub hint: Option<String>,
}

/// Complete internal accounting for one action execution.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActionExecutionRecord {
    pub effect: ActionEffect,
    pub transport: ActionTransport,
    pub requested_delivery: RequestedDelivery,
    /// The mode the actuator used. `Unknown` means it could not tell, `None`
    /// that no delivery was attempted (for example, a refusal).
    pub actual_delivery: Option<ActualDelivery>,
    pub attempts: Vec<ActionAttempt>,
    pub fallbacks: Vec<ActionFallback>,
    pub evidence: Vec<ActionEvidence>,
    pub escalation: Option<ActionEscalation>,
    pub delivered_count: Option<u32>,
    pub detail: Option<String>,
    pub refusal: Option<ActionRefusal>,
    /// Value-setting actions only: what was observed of the app's own
    /// end-of-edit for the written value.
    pub committed: Option<cua_driver_contract::ActionCommit>,
}

impl ActionExecutionRecord {
    pub fn new(
        effect: ActionEffect,
        transport: ActionTransport,
        requested_delivery: RequestedDelivery,
    ) -> Self {
        Self {
            effect,
            transport,
            requested_delivery,
            actual_delivery: None,
            attempts: Vec::new(),
            fallbacks: Vec::new(),
            evidence: Vec::new(),
            escalation: None,
            delivered_count: None,
            detail: None,
            refusal: None,
            committed: None,
        }
    }

    pub fn builder(
        effect: ActionEffect,
        transport: ActionTransport,
        requested_delivery: RequestedDelivery,
    ) -> ActionExecutionRecordBuilder {
        ActionExecutionRecordBuilder::new(effect, transport, requested_delivery)
    }

    /// A `hover` record. A cursor move gives an app nothing to confirm,
    /// so the effect is unverifiable and no app delivery applies, whether the
    /// user's real pointer or only the drawn agent cursor moved.
    pub fn cursor_move(transport: ActionTransport, call: &crate::call::Call) -> Self {
        let requested = call.requested_delivery();
        let mut record = Self::new(ActionEffect::Unverifiable, transport, requested);
        record.actual_delivery = Some(ActualDelivery::NotApplicable);
        record
    }

    pub fn validate(&self) -> Result<(), ActionRecordValidationError> {
        use ActionRecordValidationError::*;
        let undelivered = self.actual_delivery.is_none();
        match self.effect {
            ActionEffect::Confirmed if !self.has_published_evidence() => {
                Err(ConfirmedRequiresEvidence)
            }
            ActionEffect::Partial if undelivered || self.delivered_count.is_none() => {
                Err(PartialRequiresDeliveredCount)
            }
            ActionEffect::Refused if !undelivered => Err(RefusedCannotHaveDelivery),
            ActionEffect::Refused if !self.evidence.is_empty() => Err(RefusedCannotHaveEvidence),
            _ => Ok(()),
        }
    }

    fn has_published_evidence(&self) -> bool {
        self.evidence.iter().any(|e| e.kind.published().is_some())
    }

    /// Build the closed public action contract from the validated internal
    /// record. This is intentionally constructive: request data, raw
    /// transports, diagnostic detail, and non-publishable evidence never
    /// enter the value that is serialized for MCP or SDK clients.
    pub fn public_result(
        &self,
    ) -> Result<cua_driver_contract::ActionResult, ActionRecordValidationError> {
        self.validate()?;
        let evidence = self.evidence.iter().filter_map(|evidence| {
            Some(cua_driver_contract::ActionEvidence {
                kind: evidence.kind.published()?,
                detail: (!evidence.detail.is_empty()).then(|| evidence.detail.clone()),
            })
        });
        let refusal = self.refusal.as_ref();
        Ok(cua_driver_contract::ActionResult {
            effect: self.effect,
            route: self.transport.route(),
            delivery: self
                .actual_delivery
                .map(|mode| cua_driver_contract::ActionDelivery {
                    mode,
                    delivered_count: self.delivered_count,
                }),
            evidence: self.has_published_evidence().then(|| evidence.collect()),
            escalation: self.escalation.as_ref().map(|e| self.published(e.kind)),
            // The dispatch seam attaches the producer's text as the summary;
            // the record itself never carries prose that could echo request
            // data.
            summary: None,
            error: refusal
                .filter(|_| self.effect == ActionEffect::Refused)
                .map(|refusal| cua_driver_contract::ActionError {
                    code: refusal.code.clone(),
                    hint: refusal.hint.clone(),
                }),
            // The dispatch seam adds these after the record is projected.
            hint: None,
            next_call: None,
            committed: self.committed,
        })
    }

    fn published(&self, kind: EscalationKind) -> cua_driver_contract::ActionEscalation {
        use cua_driver_contract::{ActionEscalationReason as Reason, ActionEscalationTarget};
        let (target, reason) = match kind {
            EscalationKind::RetryWithForegroundDelivery => {
                (ActionEscalationTarget::Foreground, Reason::DeliveryFailed)
            }
            EscalationKind::RetryWithPixelTarget => {
                (ActionEscalationTarget::Pixel, Reason::EffectUnconfirmed)
            }
            EscalationKind::RetryWithPageAction => {
                (ActionEscalationTarget::Page, Reason::EffectUnconfirmed)
            }
            EscalationKind::PrepareSession => {
                (ActionEscalationTarget::Session, Reason::RouteUnavailable)
            }
        };
        let reason = match self.effect {
            ActionEffect::SuspectedNoop => Reason::SuspectedNoop,
            _ => reason,
        };
        cua_driver_contract::ActionEscalation { target, reason }
    }

    /// Normalize the legacy hand-written payload at the canonical dispatch
    /// seam before replacing it with the closed public action contract.
    ///
    /// This compatibility adapter is intentionally conservative: it reports
    /// `Unknown` rather than copying a requested delivery mode when the old
    /// payload did not prove what actually happened. Platform producers can
    /// attach a richer record directly as they are migrated.
    pub fn from_legacy(tool_name: &str, args: &Value, structured: &Value) -> Option<Self> {
        if !is_action_tool(tool_name) {
            return None;
        }
        let effect = legacy_effect(structured);
        // Every successful `hover` producer attaches its own record;
        // only its refusals still come through here.
        if tool_name == "click" && args["button"] == "none" && effect != ActionEffect::Refused {
            return None;
        }
        let raw_path = structured["path"]
            .as_str()
            .or_else(|| structured["route"].as_str());
        let transport = transport_from_legacy(tool_name, args, raw_path.unwrap_or(""))?;

        let mut record = Self::new(effect, transport, requested_delivery(args));
        record.actual_delivery = actual_delivery_from_legacy(args, structured, raw_path, effect);
        record.delivered_count = structured["delivered_chars"]
            .as_u64()
            .and_then(|count| u32::try_from(count).ok());
        record.committed = structured["committed"]
            .as_str()
            .and_then(cua_driver_contract::ActionCommit::from_wire);

        // Legacy `verified` alone is not proof: some producers used it as a
        // delivery acknowledgement. The value-changing tools set it after
        // comparing a fresh value against the request.
        if matches!(tool_name, "type_text" | "set_value")
            && structured["verified"] == true
            && structured["effect"] == "confirmed"
        {
            record.evidence.push(ActionEvidence {
                kind: EvidenceKind::AccessibilityReadback,
                detail: structured["verify"].as_str().unwrap_or_default().to_owned(),
            });
        }
        let escalation = &structured["escalation"];
        let kind = match escalation["recommended"].as_str() {
            Some("foreground") => Some(EscalationKind::RetryWithForegroundDelivery),
            Some("px" | "pixel") => Some(EscalationKind::RetryWithPixelTarget),
            Some("page") => Some(EscalationKind::RetryWithPageAction),
            Some("session") => Some(EscalationKind::PrepareSession),
            _ => None,
        };
        record.escalation = kind.map(|kind| ActionEscalation {
            kind,
            detail: escalation["reason"].as_str().map(str::to_owned),
        });
        // Producers may declare explicit evidence items (`{kind, detail}`);
        // only the kinds the public contract publishes can carry a
        // `confirmed` effect (screenshot comparisons stay internal).
        for item in structured["evidence"].as_array().into_iter().flatten() {
            let Ok(kind) = EvidenceKind::deserialize(&item["kind"]) else {
                continue;
            };
            if !record.evidence.iter().any(|existing| existing.kind == kind) {
                let detail = item["detail"].as_str().unwrap_or_default().to_owned();
                record.evidence.push(ActionEvidence { kind, detail });
            }
        }
        if effect == ActionEffect::Refused {
            record.refusal = legacy_refusal(structured);
        }
        if effect == ActionEffect::Confirmed && !record.has_published_evidence() {
            // A legacy string claiming "confirmed" without a trusted readback
            // is not enough to preserve that stronger statement.
            record.effect = ActionEffect::Unverifiable;
        }
        record.validate().ok()?;
        Some(record)
    }

    /// Explicit internal-only representation for recording and diagnostics.
    /// Keeping this constructor here prevents serde derives from accidentally
    /// turning the rich record into a protocol surface.
    pub fn debug_json(&self) -> Value {
        json!({
            "effect": self.effect,
            "transport": self.transport,
            "route": self.transport.route(),
            "requested_delivery": self.requested_delivery,
            "actual_delivery": self.actual_delivery,
            "delivered_count": self.delivered_count,
            "attempts": self.attempts.iter().map(|attempt| json!({
                "transport": attempt.transport,
                "delivery": attempt.delivery,
                "detail": attempt.detail,
            })).collect::<Vec<_>>(),
            "fallbacks": self.fallbacks.iter().map(|fallback| json!({
                "from": fallback.from,
                "to": fallback.to,
                "reason": fallback.reason,
            })).collect::<Vec<_>>(),
            "evidence": self.evidence.iter().map(|evidence| json!({
                "kind": evidence.kind,
                "detail": evidence.detail,
            })).collect::<Vec<_>>(),
            "escalation": self.escalation.as_ref().map(|escalation| json!({
                "kind": escalation.kind,
                "detail": escalation.detail,
            })),
            "detail": self.detail,
            "refusal": self.refusal.as_ref().map(|refusal| json!({
                "code": refusal.code,
                "hint": refusal.hint,
            })),
        })
    }
}

fn requested_delivery(args: &Value) -> RequestedDelivery {
    match args["delivery_mode"].as_str() {
        Some("foreground") => RequestedDelivery::Foreground,
        Some("background") => RequestedDelivery::Background,
        _ if args["scope"] == "desktop" => RequestedDelivery::NotApplicable,
        _ => RequestedDelivery::Background,
    }
}

/// The refusal code and hint a legacy payload carries, in either envelope
/// (`{"refusal":{code,message}}` or `{"code":…, "hint"|"message":…}`).
fn legacy_refusal(structured: &Value) -> Option<ActionRefusal> {
    let text = |pointer| structured.pointer(pointer).and_then(Value::as_str);
    let code = text("/refusal/code").or_else(|| text("/code"))?;
    let hint = ["/refusal/hint", "/refusal/message", "/hint", "/message"]
        .into_iter()
        .find_map(text);
    Some(ActionRefusal {
        code: code.to_owned(),
        hint: hint.map(str::to_owned),
    })
}

fn legacy_effect(structured: &Value) -> ActionEffect {
    if structured["status"] == "refused" {
        return ActionEffect::Refused;
    }
    ActionEffect::deserialize(&structured["effect"]).unwrap_or(ActionEffect::Unverifiable)
}

/// This platform's transport for one route.
fn native(
    macos: ActionTransport,
    windows: ActionTransport,
    linux: ActionTransport,
) -> ActionTransport {
    if cfg!(target_os = "macos") {
        macos
    } else if cfg!(target_os = "windows") {
        windows
    } else {
        linux
    }
}

fn transport_from_legacy(tool_name: &str, args: &Value, path: &str) -> Option<ActionTransport> {
    use ActionTransport::*;
    let foreground = args["delivery_mode"] == "foreground";
    let desktop = args["scope"] == "desktop";
    let global = native(MacosCgEventHid, WindowsSendInput, LinuxXTest);
    let value = native(MacosAxValue, WindowsUiaValue, LinuxAtSpiValue);
    let pointer = if foreground {
        global
    } else {
        native(MacosCgEventPid, WindowsTargetedInjection, LinuxXTest)
    };
    Some(match path {
        "ax" | "ax_fg" if matches!(tool_name, "type_text" | "set_value") => value,
        "ax" | "ax_fg" => native(MacosAxAction, WindowsUiaInvoke, LinuxAtSpiAction),
        "uia" if tool_name == "scroll" => WindowsUiaScroll,
        "uia" => WindowsUiaInvoke,
        "uia_expand_collapse" => WindowsUiaExpandCollapse,
        "uia_selection" => WindowsUiaSelection,
        "msaa" => WindowsMsaaAction,
        "post_message" | "PostMessage" => WindowsPostMessage,
        "SendInput" => WindowsSendInput,
        "atspi" | "wayland_atspi" | "x11_atspi" => LinuxAtSpiAction,
        "pty" => LinuxPty,
        // set_value's keyboard fallback on Linux: the field (or combo box)
        // is clicked open with the session's MPX pointer, or with XTest in
        // the foreground, and typed into or picked from.
        "mpx_uinput" | "mpx_pointer" | "click_type_mpx" | "click_select_mpx" => LinuxX11MpxUinput,
        "click_type_fg" | "click_select_fg" => LinuxXTest,
        "x11_xsendevent" => LinuxXSendEvent,
        "x11_pixel" | "x11_pixel_fg" | "x11_xtest_fg" | "xtest" | "xtest_desktop"
        | "xtest_core_grab" => LinuxXTest,
        "wayland_activate" | "wayland_focused" => LinuxLibei,
        "wayland_desktop" => LinuxWaylandVirtualPointer,
        "cua_compositor_inject" | "wayland_cua_compositor" => LinuxCuaCompositorInject,
        "hid" | "cgevent_hid" | "cgevent_fg" => MacosCgEventHid,
        // A GTK 3 app held AppKit-active by the activation event, with the
        // click posted to its pid as NSEvent-built events.
        "appkit_activated" => MacosCgEventPid,
        // macOS Electron `drag` through Chromium trusted input in the app's
        // main process (CDP Input or sendInputEvent).
        "trusted" => BrowserCdpInputMouse,
        "cgevent" if foreground => MacosCgEventHid,
        "cgevent" => MacosCgEventPid,
        "key_events_fg" => global,
        "key_events" if foreground => global,
        "key_events" => native(MacosCgEventPid, WindowsPostMessage, LinuxXSendEvent),
        "pixel" => pointer,
        // Only hover refusals reach here: an agent-cursor or window
        // move was aimed at the overlay.
        "" if tool_name == "click" && args["button"] == "none" && !desktop => AgentCursorOverlay,
        "" if desktop => global,
        "" => match tool_name {
            "type_text" | "press_key" if cfg!(target_os = "windows") && foreground => {
                WindowsSendInput
            }
            "type_text" | "press_key" => {
                native(MacosCgEventPid, WindowsPostMessage, LinuxXSendEvent)
            }
            "set_value" => value,
            "click" | "scroll" | "drag" | "parallel_mouse_drag" => pointer,
            _ => return None,
        },
        _ => return None,
    })
}

fn actual_delivery_from_legacy(
    args: &Value,
    structured: &Value,
    raw_path: Option<&str>,
    effect: ActionEffect,
) -> Option<ActualDelivery> {
    if effect == ActionEffect::Refused {
        return None;
    }
    if args["scope"] == "desktop" {
        return Some(ActualDelivery::NotApplicable);
    }
    // Successful legacy foreground branches either complete their activation
    // and dispatch or return an error, so the request identifies the executed
    // branch even when the payload omits a path or reuses a background label
    // such as Windows `pixel`. A requested background mode proves nothing
    // when the producer returned no route.
    let produced = structured["delivery_mode"].as_str();
    Some(
        match (produced.or(args["delivery_mode"].as_str()), raw_path) {
            (Some("foreground"), _) => ActualDelivery::Foreground,
            (Some("background"), _) if produced.is_some() => ActualDelivery::Background,
            (
                _,
                Some("hid" | "cgevent_hid" | "SendInput" | "wayland_activate" | "wayland_focused"),
            ) => ActualDelivery::Foreground,
            (_, Some(path)) if path.ends_with("_fg") => ActualDelivery::Foreground,
            (_, Some(_)) => ActualDelivery::Background,
            (_, None) => ActualDelivery::Unknown,
        },
    )
}

/// Builder that requires callers to state both effect and selected transport.
#[derive(Clone, Debug)]
pub struct ActionExecutionRecordBuilder(ActionExecutionRecord);

impl ActionExecutionRecordBuilder {
    pub fn new(
        effect: ActionEffect,
        transport: ActionTransport,
        requested: RequestedDelivery,
    ) -> Self {
        Self(ActionExecutionRecord::new(effect, transport, requested))
    }

    pub fn actual_delivery(mut self, delivery: ActualDelivery) -> Self {
        self.0.actual_delivery = Some(delivery);
        self
    }

    pub fn evidence(mut self, evidence: ActionEvidence) -> Self {
        self.0.evidence.push(evidence);
        self
    }

    pub fn escalation(mut self, escalation: ActionEscalation) -> Self {
        self.0.escalation = Some(escalation);
        self
    }

    pub fn delivered_count(mut self, delivered_count: u32) -> Self {
        self.0.delivered_count = Some(delivered_count);
        self
    }

    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        self.0.detail = Some(detail.into());
        self
    }

    pub fn build(self) -> Result<ActionExecutionRecord, ActionRecordValidationError> {
        self.0.validate()?;
        Ok(self.0)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ActionRecordValidationError {
    ConfirmedRequiresEvidence,
    PartialRequiresDeliveredCount,
    RefusedCannotHaveDelivery,
    RefusedCannotHaveEvidence,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn evidence() -> ActionEvidence {
        ActionEvidence {
            kind: EvidenceKind::AccessibilityReadback,
            detail: "value changed".to_owned(),
        }
    }

    #[test]
    fn hyprland_foreground_does_not_claim_isolated_background_delivery() {
        let record = ActionExecutionRecord::builder(
            ActionEffect::Unverifiable,
            ActionTransport::LinuxHyprlandForegroundInput,
            RequestedDelivery::Foreground,
        )
        .actual_delivery(ActualDelivery::Foreground)
        .build()
        .unwrap();
        assert_eq!(
            record.public_result().unwrap().route,
            ActionRoute::GlobalInput
        );
        assert_eq!(
            ActionTransport::LinuxHyprlandIsolatedInput.route(),
            ActionRoute::SyntheticEvents
        );
    }

    #[test]
    fn confirmed_requires_evidence() {
        assert_eq!(
            ActionExecutionRecord::new(
                ActionEffect::Confirmed,
                ActionTransport::MacosAxAction,
                RequestedDelivery::Background,
            )
            .validate(),
            Err(ActionRecordValidationError::ConfirmedRequiresEvidence)
        );

        assert!(ActionExecutionRecord::builder(
            ActionEffect::Confirmed,
            ActionTransport::MacosAxAction,
            RequestedDelivery::Background,
        )
        .evidence(evidence())
        .build()
        .is_ok());
    }

    #[test]
    fn partial_requires_delivered_count() {
        assert_eq!(
            ActionExecutionRecord::new(
                ActionEffect::Partial,
                ActionTransport::WindowsSendInput,
                RequestedDelivery::Foreground,
            )
            .validate(),
            Err(ActionRecordValidationError::PartialRequiresDeliveredCount)
        );

        let mut record = ActionExecutionRecord::new(
            ActionEffect::Partial,
            ActionTransport::WindowsSendInput,
            RequestedDelivery::Foreground,
        );
        record.delivered_count = Some(1);
        assert_eq!(
            record.validate(),
            Err(ActionRecordValidationError::PartialRequiresDeliveredCount),
            "a count without an actual delivery cannot form a valid public partial result"
        );
    }

    #[test]
    fn refused_cannot_claim_delivery_or_evidence() {
        let delivery = ActionExecutionRecord::builder(
            ActionEffect::Refused,
            ActionTransport::BrowserCdpInputMouse,
            RequestedDelivery::NotApplicable,
        )
        .actual_delivery(ActualDelivery::Unknown)
        .build();
        assert_eq!(
            delivery,
            Err(ActionRecordValidationError::RefusedCannotHaveDelivery)
        );

        let evidence = ActionExecutionRecord::builder(
            ActionEffect::Refused,
            ActionTransport::BrowserCdpInputMouse,
            RequestedDelivery::NotApplicable,
        )
        .evidence(evidence())
        .build();
        assert_eq!(
            evidence,
            Err(ActionRecordValidationError::RefusedCannotHaveEvidence)
        );
    }

    #[test]
    fn projection_contains_only_outcome_information() {
        let projection = ActionExecutionRecord::builder(
            ActionEffect::Confirmed,
            ActionTransport::LinuxLibei,
            RequestedDelivery::Foreground,
        )
        .actual_delivery(ActualDelivery::Foreground)
        .evidence(evidence())
        .delivered_count(1)
        .detail("portal session accepted input")
        .build()
        .unwrap()
        .public_result()
        .unwrap();

        assert_eq!(projection.effect, ActionEffect::Confirmed);
        assert_eq!(projection.route, ActionRoute::GlobalInput);
        assert_eq!(
            projection.delivery,
            Some(cua_driver_contract::ActionDelivery {
                mode: ActualDelivery::Foreground,
                delivered_count: Some(1),
            })
        );
        assert!(projection.evidence.is_some());
    }

    #[test]
    fn projection_filters_non_publishable_evidence() {
        let record = ActionExecutionRecord::builder(
            ActionEffect::Unverifiable,
            ActionTransport::MacosCgEventHid,
            RequestedDelivery::Foreground,
        )
        .evidence(ActionEvidence {
            kind: EvidenceKind::ScreenshotComparison,
            detail: "pixels changed".to_owned(),
        })
        .build()
        .unwrap();

        assert_eq!(record.public_result().unwrap().evidence, None);
    }

    #[test]
    fn escalation_projection_preserves_decision_critical_reasons() {
        use cua_driver_contract::{ActionEscalationReason, ActionEscalationTarget};

        let cases = [
            (
                EscalationKind::RetryWithPixelTarget,
                ActionEscalationTarget::Pixel,
                ActionEscalationReason::EffectUnconfirmed,
            ),
            (
                EscalationKind::RetryWithPageAction,
                ActionEscalationTarget::Page,
                ActionEscalationReason::EffectUnconfirmed,
            ),
            (
                EscalationKind::RetryWithForegroundDelivery,
                ActionEscalationTarget::Foreground,
                ActionEscalationReason::DeliveryFailed,
            ),
            (
                EscalationKind::PrepareSession,
                ActionEscalationTarget::Session,
                ActionEscalationReason::RouteUnavailable,
            ),
        ];

        for (kind, target, reason) in cases {
            let result = ActionExecutionRecord::builder(
                ActionEffect::Unverifiable,
                ActionTransport::MacosCgEventPid,
                RequestedDelivery::Background,
            )
            .escalation(ActionEscalation { kind, detail: None })
            .build()
            .unwrap()
            .public_result()
            .unwrap();
            assert_eq!(
                result.escalation,
                Some(cua_driver_contract::ActionEscalation { target, reason })
            );
        }
    }

    #[test]
    fn public_result_is_the_closed_contract_not_a_serialized_debug_record() {
        let result = ActionExecutionRecord::builder(
            ActionEffect::Confirmed,
            ActionTransport::MacosAxValue,
            RequestedDelivery::Background,
        )
        .actual_delivery(ActualDelivery::Background)
        .evidence(ActionEvidence {
            kind: EvidenceKind::AccessibilityReadback,
            detail: "value read back as 42".to_owned(),
        })
        .detail("pid=42 window_id=7 x=10 y=20")
        .build()
        .unwrap()
        .public_result()
        .unwrap();

        let value = serde_json::to_value(result).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "effect": "confirmed",
                "route": "accessibility",
                "delivery": {"mode": "background"},
                "evidence": [{"kind": "value_readback", "detail": "value read back as 42"}]
            })
        );
        let rendered = value.to_string();
        for forbidden in [
            "pid",
            "window_id",
            "\"x\"",
            "\"y\"",
            "macos_ax_value",
            "requested_delivery",
        ] {
            assert!(
                !rendered.contains(forbidden),
                "public ActionResult leaked {forbidden}: {rendered}"
            );
        }
    }

    #[test]
    fn system_api_value_readback_projects_without_transport_details() {
        let result = ActionExecutionRecord::builder(
            ActionEffect::Confirmed,
            ActionTransport::WindowsSetWindowPos,
            RequestedDelivery::NotApplicable,
        )
        .actual_delivery(ActualDelivery::NotApplicable)
        .evidence(ActionEvidence {
            kind: EvidenceKind::ValueReadback,
            detail: "GetWindowRect matched exact HWND geometry".into(),
        })
        .build()
        .unwrap()
        .public_result()
        .unwrap();

        assert_eq!(
            serde_json::to_value(result).unwrap(),
            serde_json::json!({
                "effect": "confirmed",
                "route": "system_api",
                "delivery": {"mode": "not_applicable"},
                "evidence": [{"kind": "value_readback", "detail": "GetWindowRect matched exact HWND geometry"}]
            })
        );
    }

    /// What every `hover` producer publishes: only a cursor moved, so
    /// no effect is provable and no app delivery applies. The route is
    /// global input for the user's real pointer and synthetic events for the
    /// drawn agent cursor, including window-target hover moves.
    #[test]
    fn hover_publishes_the_pinned_cursor_projection() {
        let projection = |route: &str| {
            serde_json::json!({
                "effect": "unverifiable",
                "route": route,
                "delivery": {"mode": "not_applicable"},
            })
        };
        let cases = [
            (ActionTransport::MacosCgEventHid, "global_input"),
            (ActionTransport::WindowsSetCursorPos, "global_input"),
            (ActionTransport::LinuxWaylandVirtualPointer, "global_input"),
            (ActionTransport::LinuxXTest, "global_input"),
            (ActionTransport::AgentCursorOverlay, "synthetic_events"),
        ];
        for (transport, route) in cases {
            let record = ActionExecutionRecord::cursor_move(transport, &Default::default());
            assert_eq!(
                serde_json::to_value(record.public_result().unwrap()).unwrap(),
                projection(route),
                "{transport:?}"
            );
        }
    }

    /// A `hover` producer builds its own record; a text-only result
    /// no longer normalizes, so a producer that drops its record fails at
    /// the dispatch seam instead of publishing a guessed route.
    #[test]
    fn hover_is_not_interpreted_from_legacy_payloads() {
        for args in [
            serde_json::json!({"button":"none","x": 1, "y": 1}),
            serde_json::json!({"button":"none","x": 1, "y": 1, "scope": "desktop"}),
        ] {
            assert_eq!(
                ActionExecutionRecord::from_legacy("click", &args, &serde_json::Value::Null),
                None,
                "{args}"
            );
        }
    }

    /// A refused agent-cursor move, such as macOS without its overlay
    /// host, still records a refusal on the overlay route.
    #[test]
    fn hover_refusal_normalizes_on_the_overlay_route() {
        let record = ActionExecutionRecord::from_legacy(
            "click",
            &serde_json::json!({"button":"none","x": 10, "y": 20}),
            &serde_json::json!({
                "status": "refused",
                "refusal": {
                    "code": "facility_unavailable",
                    "facility": "macos_cursor_overlay",
                    "message": "macOS agent cursor overlay is unavailable",
                }
            }),
        )
        .expect("a hover refusal normalizes");
        assert_eq!(record.effect, ActionEffect::Refused);
        assert_eq!(record.transport, ActionTransport::AgentCursorOverlay);
    }

    /// The macOS Electron background `drag` result, exactly as
    /// `platform-macos` returns it, keeps its trusted-input projection.
    #[test]
    fn electron_trusted_drag_keeps_its_trusted_input_projection() {
        let record = ActionExecutionRecord::from_legacy(
            "drag",
            &serde_json::json!({"pid": 42, "window_id": 7}),
            &serde_json::json!({
                "path": "trusted",
                "electron_route": "cdp",
                "drag_intercepted": false,
                "html5_drop": false,
                "delivery_mode": "background",
                "verified": false,
                "effect": "unverifiable",
            }),
        )
        .expect("an Electron trusted drag normalizes");
        assert_eq!(
            serde_json::to_value(record.public_result().unwrap()).unwrap(),
            serde_json::json!({
                "effect": "unverifiable",
                "route": "trusted_input",
                "delivery": {"mode": "background"},
            })
        );
    }

    #[test]
    fn confirmed_rejects_debug_only_evidence() {
        let record = ActionExecutionRecord::builder(
            ActionEffect::Confirmed,
            ActionTransport::MacosCgEventHid,
            RequestedDelivery::Foreground,
        )
        .evidence(ActionEvidence {
            kind: EvidenceKind::ScreenshotComparison,
            detail: "pixels changed".to_owned(),
        })
        .build();
        assert_eq!(
            record,
            Err(ActionRecordValidationError::ConfirmedRequiresEvidence)
        );
    }

    #[test]
    fn legacy_value_readback_preserves_truth_without_echoing_target() {
        let args = serde_json::json!({
            "pid": 42,
            "window_id": 77,
            "x": 12,
            "y": 18,
            "delivery_mode": "background",
        });
        let structured = serde_json::json!({
            "path": "ax",
            "verified": true,
            "verify": "confirmed",
            "effect": "confirmed",
        });
        let record = ActionExecutionRecord::from_legacy("type_text", &args, &structured)
            .expect("legacy action should normalize");
        assert_eq!(record.effect, ActionEffect::Confirmed);
        assert_eq!(record.requested_delivery, RequestedDelivery::Background);
        assert_eq!(record.actual_delivery, Some(ActualDelivery::Background));
        let debug = record.debug_json();
        let rendered = debug.to_string();
        assert!(!rendered.contains("\"pid\""));
        assert!(!rendered.contains("\"window_id\""));
        assert!(!rendered.contains("\"x\""));
        assert!(!rendered.contains("\"y\""));
    }

    /// The verdict is the only signal a caller has for "did the app take the
    /// value", so it has to reach the public result unchanged — and a stale
    /// boolean spelling must not be read as a claim.
    #[test]
    fn legacy_commit_verdict_reaches_the_public_result() {
        use cua_driver_contract::ActionCommit;
        let args = serde_json::json!({ "pid": 42, "window_id": 77 });
        for (raw, expected) in [
            (
                serde_json::json!("committed"),
                Some(ActionCommit::Committed),
            ),
            (
                serde_json::json!("not_committed"),
                Some(ActionCommit::NotCommitted),
            ),
            (serde_json::json!("unproven"), Some(ActionCommit::Unproven)),
            (serde_json::json!(true), None),
            (serde_json::json!("yes"), None),
        ] {
            let structured = serde_json::json!({
                "path": "key_events",
                "verified": true,
                "verify": "confirmed",
                "effect": "confirmed",
                "committed": raw,
            });
            let record = ActionExecutionRecord::from_legacy("set_value", &args, &structured)
                .expect("legacy set_value should normalize");
            assert_eq!(record.committed, expected, "{structured}");
            assert_eq!(
                record.public_result().expect("public result").committed,
                expected
            );
        }
    }

    #[test]
    fn legacy_pointer_and_key_acknowledgements_cannot_become_confirmed() {
        for tool in [
            "click",
            "scroll",
            "drag",
            "parallel_mouse_drag",
            "press_key",
        ] {
            let record = ActionExecutionRecord::from_legacy(
                tool,
                &serde_json::json!({"delivery_mode": "background"}),
                &serde_json::json!({
                    "path": "ax",
                    "verified": true,
                    "verify": "confirmed",
                    "effect": "confirmed",
                }),
            )
            .unwrap_or_else(|| panic!("{tool} legacy action should normalize"));
            assert_eq!(
                record.effect,
                ActionEffect::Unverifiable,
                "{tool} cannot confirm from a delivery acknowledgement"
            );
            assert!(record.evidence.is_empty());
        }
    }

    #[test]
    fn linux_set_value_keyboard_fallback_paths_normalize() {
        // A successful set_value fallback must carry an execution record;
        // without a transport the registry reports action_outcome_mismatch.
        for (path, mode, transport, delivery) in [
            (
                "click_type_fg",
                "foreground",
                ActionTransport::LinuxXTest,
                ActualDelivery::Foreground,
            ),
            (
                "click_select_fg",
                "foreground",
                ActionTransport::LinuxXTest,
                ActualDelivery::Foreground,
            ),
            (
                "click_type_mpx",
                "background",
                ActionTransport::LinuxX11MpxUinput,
                ActualDelivery::Background,
            ),
            (
                "click_select_mpx",
                "background",
                ActionTransport::LinuxX11MpxUinput,
                ActualDelivery::Background,
            ),
        ] {
            let record = ActionExecutionRecord::from_legacy(
                "set_value",
                &serde_json::json!({ "delivery_mode": mode }),
                &serde_json::json!({ "path": path, "verified": false, "effect": "unverifiable" }),
            )
            .unwrap_or_else(|| panic!("{path} should normalize"));
            assert_eq!(record.transport, transport, "{path}");
            assert_eq!(record.actual_delivery, Some(delivery), "{path}");
            record.public_result().expect("public result");
        }
    }

    #[test]
    fn mpx_pointer_window_change_evidence_publishes_confirmed_effect() {
        // Linux MPX real-pointer click that opened a context menu: the popup
        // appearing is window-change evidence, so `confirmed` survives.
        let record = ActionExecutionRecord::from_legacy(
            "click",
            &serde_json::json!({"delivery_mode": "background", "button":"right"}),
            &serde_json::json!({
                "path": "mpx_pointer",
                "verified": true,
                "effect": "confirmed",
                "evidence": [
                    {"kind": "window_change", "detail": "1 popup window(s) appeared"},
                    {"kind": "screenshot_comparison", "detail": "4.4% of the region changed"}
                ],
            }),
        )
        .expect("mpx pointer click should normalize");
        assert_eq!(record.transport, ActionTransport::LinuxX11MpxUinput);
        assert_eq!(record.effect, ActionEffect::Confirmed);
        assert_eq!(record.evidence.len(), 2);
        let public = record.public_result().expect("public result");
        assert_eq!(public.effect, cua_driver_contract::ActionEffect::Confirmed);
        // Only the publishable kind is projected.
        assert_eq!(public.evidence.as_ref().map(Vec::len), Some(1));
    }

    #[test]
    fn mpx_pointer_screenshot_evidence_alone_stays_unverifiable() {
        let record = ActionExecutionRecord::from_legacy(
            "click",
            &serde_json::json!({"delivery_mode": "background"}),
            &serde_json::json!({
                "path": "mpx_pointer",
                "verified": true,
                "effect": "confirmed",
                "evidence": [{"kind": "screenshot_comparison", "detail": "2.8% changed"}],
            }),
        )
        .expect("mpx pointer click should normalize");
        assert_eq!(record.effect, ActionEffect::Unverifiable);
        assert_eq!(record.evidence.len(), 1);
        assert_eq!(
            ActionExecutionRecord::from_legacy(
                "drag",
                &serde_json::json!({"delivery_mode": "background"}),
                &serde_json::json!({"path": "x11_xsendevent", "verified": false, "effect": "unverifiable"}),
            )
            .expect("legacy xsendevent drag should normalize")
            .transport,
            ActionTransport::LinuxXSendEvent
        );
    }

    #[test]
    fn click_selection_readback_preserves_confirmed_effect() {
        let record = ActionExecutionRecord::from_legacy(
            "click",
            &serde_json::json!({"delivery_mode": "background"}),
            &serde_json::json!({
                "path": "cgevent",
                "verified": true,
                "effect": "confirmed",
                "evidence": [{"kind": "accessibility_readback"}],
            }),
        )
        .expect("verified selection click should normalize");

        assert_eq!(record.effect, ActionEffect::Confirmed);
        assert_eq!(record.evidence.len(), 1);
        assert_eq!(record.evidence[0].kind, EvidenceKind::AccessibilityReadback);
        assert_eq!(
            serde_json::to_value(record.public_result().expect("public result")).unwrap(),
            serde_json::json!({
                "effect": "confirmed",
                "route": "synthetic_events",
                "delivery": {"mode": "background"},
                "evidence": [{"kind": "value_readback"}],
            })
        );
    }

    #[test]
    fn successful_foreground_pixel_branch_reports_actual_global_delivery() {
        let record = ActionExecutionRecord::from_legacy(
            "click",
            &serde_json::json!({"delivery_mode": "foreground"}),
            &serde_json::json!({
                "path": "pixel",
                "verified": false,
                "effect": "unverifiable",
            }),
        )
        .expect("foreground pixel action should normalize");
        assert_eq!(record.actual_delivery, Some(ActualDelivery::Foreground));
        assert_eq!(record.transport.route(), ActionRoute::GlobalInput);
        let public = record.public_result().expect("public ActionResult");
        assert_eq!(
            public.delivery.map(|delivery| delivery.mode),
            Some(cua_driver_contract::ActionDeliveryMode::Foreground)
        );
        assert_eq!(public.route, cua_driver_contract::ActionRoute::GlobalInput);
    }

    #[test]
    fn foreground_cgevent_path_is_preserved_when_effect_is_unverifiable() {
        let record = ActionExecutionRecord::from_legacy(
            "click",
            &serde_json::json!({"delivery_mode": "foreground"}),
            &serde_json::json!({
                "path": "cgevent_fg",
                "verified": false,
                "effect": "unverifiable",
            }),
        )
        .expect("foreground CGEvent result should normalize");

        assert_eq!(record.transport, ActionTransport::MacosCgEventHid);
        assert_eq!(record.actual_delivery, Some(ActualDelivery::Foreground));

        let public = record.public_result().expect("public ActionResult");
        assert_eq!(
            public.effect,
            cua_driver_contract::ActionEffect::Unverifiable
        );
        assert_eq!(public.route, cua_driver_contract::ActionRoute::GlobalInput);
        assert_eq!(
            public.delivery.map(|delivery| delivery.mode),
            Some(cua_driver_contract::ActionDeliveryMode::Foreground)
        );
    }

    #[test]
    fn producer_emitted_delivery_wins_over_requested_delivery() {
        let record = ActionExecutionRecord::from_legacy(
            "scroll",
            &serde_json::json!({"delivery_mode": "foreground"}),
            &serde_json::json!({
                "path": "uia",
                "delivery_mode": "background",
                "verified": false,
                "effect": "unverifiable",
            }),
        )
        .expect("producer delivery fact should normalize");
        assert_eq!(record.actual_delivery, Some(ActualDelivery::Background));
        assert_eq!(record.transport.route(), ActionRoute::Accessibility);
    }

    #[test]
    fn legacy_confirmation_without_readback_is_downgraded() {
        let record = ActionExecutionRecord::from_legacy(
            "type_text",
            &serde_json::json!({"delivery_mode": "background"}),
            &serde_json::json!({
                "path": "key_events",
                "effect": "confirmed",
                "characters": 3,
            }),
        )
        .expect("legacy action should normalize");
        assert_eq!(record.effect, ActionEffect::Unverifiable);
        assert!(record.evidence.is_empty());
        assert_eq!(
            record.delivered_count, None,
            "legacy request-count echoes are not delivery evidence"
        );
    }

    #[test]
    fn legacy_partial_requires_an_explicit_delivered_count() {
        assert!(
            ActionExecutionRecord::from_legacy(
                "type_text",
                &serde_json::json!({}),
                &serde_json::json!({
                    "path": "key_events",
                    "effect": "partial",
                    "chars": 3,
                    "requested_chars": 3,
                }),
            )
            .is_none(),
            "requested character counts must not be published as delivered counts"
        );

        let record = ActionExecutionRecord::from_legacy(
            "type_text",
            &serde_json::json!({}),
            &serde_json::json!({
                "path": "key_events",
                "effect": "partial",
                "requested_chars": 3,
                "delivered_chars": 2,
            }),
        )
        .expect("an explicit delivered count should normalize");
        assert_eq!(record.delivered_count, Some(2));
    }

    #[test]
    fn every_known_legacy_action_path_normalizes() {
        let paths = [
            "ax",
            "ax_fg",
            "uia",
            "uia_expand_collapse",
            "uia_selection",
            "msaa",
            "post_message",
            "PostMessage",
            "SendInput",
            "atspi",
            "wayland_atspi",
            "x11_atspi",
            "pty",
            "x11_pixel",
            "x11_pixel_fg",
            "x11_xtest_fg",
            "xtest",
            "xtest_desktop",
            "xtest_core_grab",
            "wayland_activate",
            "wayland_focused",
            "wayland_desktop",
            "cua_compositor_inject",
            "wayland_cua_compositor",
            "hid",
            "cgevent_hid",
            "cgevent",
            "cgevent_fg",
            "appkit_activated",
            "trusted",
            "key_events",
            "key_events_fg",
            "pixel",
        ];
        for path in paths {
            assert!(
                ActionExecutionRecord::from_legacy(
                    "click",
                    &serde_json::json!({"delivery_mode": "background"}),
                    &serde_json::json!({
                        "path": path,
                        "effect": "unverifiable",
                    }),
                )
                .is_some(),
                "legacy path {path} must normalize before the breaking cutover"
            );
        }
    }

    #[test]
    fn foreground_macos_drag_path_uses_hid_transport() {
        let record = ActionExecutionRecord::from_legacy(
            "drag",
            &serde_json::json!({"delivery_mode": "foreground"}),
            &serde_json::json!({
                "path": "cgevent_hid",
                "effect": "unverifiable",
            }),
        )
        .expect("foreground macOS drag should normalize");

        assert_eq!(record.transport, ActionTransport::MacosCgEventHid);
        assert_eq!(record.actual_delivery, Some(ActualDelivery::Foreground));
    }

    #[test]
    fn every_legacy_text_only_action_is_conservatively_unverifiable() {
        let tools = [
            "click",
            "scroll",
            "drag",
            "parallel_mouse_drag",
            "type_text",
            "press_key",
            "set_value",
        ];

        for tool in tools {
            let record = ActionExecutionRecord::from_legacy(
                tool,
                &serde_json::json!({}),
                &serde_json::Value::Null,
            )
            .unwrap_or_else(|| panic!("legacy text-only action {tool} must normalize"));
            assert_eq!(
                record.effect,
                ActionEffect::Unverifiable,
                "legacy text-only action {tool} must never imply confirmation"
            );
            record
                .public_result()
                .unwrap_or_else(|error| panic!("{tool} must publish: {error:?}"));
        }
    }
}
