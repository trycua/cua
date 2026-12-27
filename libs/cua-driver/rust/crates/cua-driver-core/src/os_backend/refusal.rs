// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Why a call was not done. Native code gives a code and a few words of its
//! own, such as the native call that failed. How a client reads them is the
//! same for every code and every OS, and is written once, here.

use crate::{
    action_record::{ActionExecutionRecord, EscalationKind},
    background_input::{refusal_codes, BackgroundRefusal},
    capture_runtime::{admission_error_code, admission_session_hint},
    observations::ObservationRefusal,
    protocol::{Content, ToolResult},
    screen_lock, security_prompt,
};
use serde::Serialize;
use serde_json::{json, Value};
use std::{borrow::Cow, fmt};

/// What a client can switch on. What tells two causes of one code apart is
/// the refusal's [`Fault::reason`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalCode {
    InvalidArguments,
    WindowNotFound,
    /// The window belongs to another process.
    WindowPidMismatch,
    AmbiguousWindowTarget,
    WindowMinimized,
    /// The element is gone, or is not the one that was read.
    StaleElementToken,
    /// The element shows nowhere it could be pressed.
    ElementNotVisible,
    ElementDisabled,
    /// Another window is over the point.
    TargetOccluded,
    AppUnresponsive,
    /// Background input does not reach the target.
    BackgroundUnavailable,
    /// The target runs at a higher integrity level.
    BackgroundUipiBlocked,
    ForegroundUnavailable,
    PermissionDenied,
    /// A system prompt that only the user may answer.
    SecurityPromptProtected,
    ScreenLocked,
    DisplayAsleep,
    /// The user kept using the mouse or keyboard.
    UserBusy,
    SetValueUnavailable,
    MenuPathUnavailable,
    CaptureUnavailable,
    /// Nothing proves which window the pixels are of.
    SurfaceIdentityUnproven,
    /// A part of the driver is not running.
    FacilityUnavailable,
    /// It was tried and failed.
    OperationFailed,
}

impl RefusalCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidArguments => "invalid_arguments",
            Self::WindowNotFound => "window_not_found",
            Self::WindowPidMismatch => "window_pid_mismatch",
            Self::AmbiguousWindowTarget => "ambiguous_window_target",
            Self::WindowMinimized => "window_minimized",
            Self::StaleElementToken => "stale_element_token",
            Self::ElementNotVisible => "element_not_visible",
            Self::ElementDisabled => "element_disabled",
            Self::TargetOccluded => "target_occluded",
            Self::AppUnresponsive => "app_unresponsive",
            Self::BackgroundUnavailable => "background_unavailable",
            Self::BackgroundUipiBlocked => "background_uipi_blocked",
            Self::ForegroundUnavailable => "foreground_unavailable",
            Self::PermissionDenied => "permission_denied",
            Self::SecurityPromptProtected => security_prompt::SECURITY_PROMPT_PROTECTED,
            Self::ScreenLocked => "screen_locked",
            Self::DisplayAsleep => "display_asleep",
            Self::UserBusy => "user_busy",
            Self::SetValueUnavailable => "set_value_unavailable",
            Self::MenuPathUnavailable => "menu_path_unavailable",
            Self::CaptureUnavailable => "capture_unavailable",
            Self::SurfaceIdentityUnproven => "surface_identity_unproven",
            Self::FacilityUnavailable => "facility_unavailable",
            Self::OperationFailed => "operation_failed",
        }
    }

    /// The way on that every refusal with this code has.
    fn hint(self) -> Option<&'static str> {
        Some(match self {
            Self::WindowNotFound | Self::WindowPidMismatch => {
                "Call list_windows for a current pid and window_id."
            }
            Self::AmbiguousWindowTarget => "Pass window_id.",
            Self::WindowMinimized => {
                "Restore the window with bring_to_front if the user allows it."
            }
            Self::StaleElementToken => "Call get_window_state again and act on the new snapshot.",
            Self::ElementNotVisible => "Scroll it into view, then call get_window_state again.",
            Self::AppUnresponsive => "Retry once the app responds.",
            Self::UserBusy => "Retry when the user is idle.",
            Self::ScreenLocked => "Retry once the user has unlocked the screen.",
            _ => return None,
        })
    }
}

/// What the refused call left behind.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Effect {
    /// Nothing was sent.
    #[default]
    Refused,
    /// It was tried, and did not happen.
    Failed,
    /// Input went out, and may have done its work.
    Uncertain,
}

impl Effect {
    fn as_str(self) -> &'static str {
        match self {
            Self::Refused => "refused",
            Self::Failed => "none",
            Self::Uncertain => "unknown",
        }
    }
}

/// One pixel in both frames: as the caller passed it, and on the screen.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PixelPoint {
    pub window: (i32, i32),
    pub screen: Option<(i32, i32)>,
}

/// Why a call was not done, and what is known around it.
#[derive(Debug)]
pub struct Fault {
    pub code: RefusalCode,
    pub effect: Effect,
    /// The cause, for a client that tells it apart from others of the code.
    pub reason: Option<&'static str>,
    /// The cause in the words of who found it, without a full stop.
    pub detail: Cow<'static, str>,
    pub escalation: Option<EscalationKind>,
    /// The process and the window the call was about.
    pub target: (Option<u32>, Option<u64>),
    /// The point a pixel action resolved to, so that a mistaken coordinate
    /// frame is visible.
    pub at: Option<PixelPoint>,
    /// Something the caller must know beside the refusal.
    pub caution: Option<Cow<'static, str>>,
    /// What the recording keeps of input that went out all the same.
    pub sent: Option<Box<ActionExecutionRecord>>,
}

#[derive(Debug, thiserror::Error)]
pub enum Refusal {
    /// The token or screenshot behind the call is not one it can act on. Only
    /// the store knows which one is.
    #[error(transparent)]
    Stale(Box<ObservationRefusal>),
    #[error("{0}")]
    Fault(Box<Fault>),
}

impl Refusal {
    pub fn new(code: RefusalCode, detail: impl Into<Cow<'static, str>>) -> Self {
        Self::Fault(Box::new(Fault {
            code,
            effect: Effect::default(),
            reason: None,
            detail: detail.into(),
            escalation: None,
            target: (None, None),
            at: None,
            caution: None,
            sent: None,
        }))
    }

    /// Background input does not reach the target, and foreground input does.
    pub fn background(detail: impl Into<Cow<'static, str>>) -> Self {
        Self::new(RefusalCode::BackgroundUnavailable, detail)
            .escalate(EscalationKind::RetryWithForegroundDelivery)
    }

    /// It was tried, and failed in these words.
    pub fn failed(detail: impl Into<Cow<'static, str>>) -> Self {
        Self::new(RefusalCode::OperationFailed, detail).effect(Effect::Failed)
    }

    /// Input went out, and nothing says what it did.
    pub fn uncertain(detail: impl Into<Cow<'static, str>>) -> Self {
        Self::new(RefusalCode::OperationFailed, detail).effect(Effect::Uncertain)
    }

    /// A worker that panicked or was cancelled.
    pub fn task(error: tokio::task::JoinError) -> Self {
        Self::failed(format!("Task error: {error}"))
    }

    /// The screenshot behind a point can't admit the action.
    pub fn capture(error: &anyhow::Error) -> Self {
        let hint = admission_session_hint(error);
        ObservationRefusal::capture(admission_error_code(error), error.to_string(), hint).into()
    }

    /// The exact-target decision, which keeps its own code as the reason when
    /// it is finer than the published one.
    pub fn gate(refusal: &BackgroundRefusal) -> Self {
        let code = match refusal.code {
            refusal_codes::WINDOW_NOT_FOUND => RefusalCode::WindowNotFound,
            refusal_codes::OWNER_PID_MISMATCH => RefusalCode::WindowPidMismatch,
            refusal_codes::MINIMIZED_OR_HIDDEN => RefusalCode::WindowMinimized,
            refusal_codes::SCREEN_LOCKED => RefusalCode::ScreenLocked,
            refusal_codes::APP_UNRESPONSIVE => RefusalCode::AppUnresponsive,
            _ => RefusalCode::BackgroundUnavailable,
        };
        let detail = match refusal.advice {
            Some(advice) => format!("{}; {advice}", refusal.reason),
            None => refusal.reason.clone(),
        };
        Self::new(code, detail).reason(refusal.code)
    }

    fn with(mut self, set: impl FnOnce(&mut Fault)) -> Self {
        if let Self::Fault(fault) = &mut self {
            set(fault);
        }
        self
    }

    pub fn effect(self, effect: Effect) -> Self {
        self.with(|fault| fault.effect = effect)
    }

    pub fn reason(self, reason: &'static str) -> Self {
        self.with(|fault| fault.reason = Some(reason))
    }

    /// Another way that reaches the target.
    pub fn escalate(self, way: EscalationKind) -> Self {
        self.with(|fault| fault.escalation = Some(way))
    }

    pub fn target(self, pid: impl Into<Option<u32>>, window: impl Into<Option<u64>>) -> Self {
        self.with(|fault| fault.target = (pid.into(), window.into()))
    }

    /// Name the pixel a pointer action was aimed at.
    pub fn at(self, point: PixelPoint) -> Self {
        self.with(|fault| fault.at = Some(point))
    }

    /// Say this beside the refusal.
    pub fn beside(self, caution: impl Into<Cow<'static, str>>) -> Self {
        self.with(|fault| fault.caution = Some(caution.into()))
    }

    /// Some of the input went out first: `record` is what the recording keeps
    /// of it.
    pub fn after(self, record: ActionExecutionRecord) -> Self {
        self.with(|fault| fault.sent = Some(Box::new(record)))
    }

    pub fn fault(&self) -> Option<&Fault> {
        match self {
            Self::Fault(fault) => Some(fault),
            Self::Stale(_) => None,
        }
    }

    /// Whether this is why.
    pub fn is(&self, code: RefusalCode) -> bool {
        self.fault().is_some_and(|fault| fault.code == code)
    }

    /// The published code.
    pub fn code(&self) -> &str {
        match self {
            Self::Stale(refusal) => refusal.code(),
            Self::Fault(fault) => fault.code.as_str(),
        }
    }

    /// The object published beside the message.
    pub(crate) fn fields(&self) -> Value {
        match self {
            Self::Stale(refusal) => json!({"code": refusal.code()}),
            Self::Fault(fault) => fault.fields(&fault.to_string()),
        }
    }
}

impl From<ObservationRefusal> for Refusal {
    fn from(refusal: ObservationRefusal) -> Self {
        Self::Stale(Box::new(refusal))
    }
}

/// An error keeps the refusal it carries. Of any other only the outer message
/// is shown: a cause can name paths the caller did not.
impl From<anyhow::Error> for Refusal {
    fn from(error: anyhow::Error) -> Self {
        let error = match error.downcast::<Self>() {
            Ok(refusal) => return refusal,
            Err(error) => error.to_string(),
        };
        screen_lock::refusal_from_message(&error).unwrap_or_else(|| Self::failed(error))
    }
}

/// Input that went out and may or may not have taken effect: an error that
/// says so, so that nobody sends it a second time.
impl super::DeliveryOutcome {
    pub fn lost(self, cause: impl Into<Cow<'static, str>>) -> Refusal {
        Refusal::uncertain(cause).after(self.record)
    }
}

/// What a client calls the way, and what to do there.
fn way(kind: EscalationKind) -> (&'static str, &'static str) {
    match kind {
        EscalationKind::RetryWithForegroundDelivery => (
            "foreground",
            "Retry with delivery_mode:\"foreground\" if nobody is using this screen or the user \
             agrees.",
        ),
        EscalationKind::RetryWithPixelTarget => ("px", "Act by pixel (x,y) from a new screenshot."),
        EscalationKind::RetryWithPageAction => (
            "page",
            "Use the browser tools, starting with get_browser_state.",
        ),
        EscalationKind::PrepareSession => ("session", "Prepare the session first."),
    }
}

impl Fault {
    /// The way on, if there is one.
    fn hint(&self) -> Option<&'static str> {
        let way = self.escalation.map(|kind| way(kind).1);
        way.or_else(|| self.code.hint())
    }

    fn fields(&self, text: &str) -> Value {
        let mut fields = json!({
            "code": self.code,
            "effect": self.effect.as_str(),
            "status": if self.effect == Effect::Refused { "refused" } else { "failed" },
            "refusal": {"code": self.code, "message": text},
        });
        let mut publish = |name: &str, value: Value| {
            if !value.is_null() {
                fields[name] = value;
            }
        };
        publish("reason", json!(self.reason));
        publish("pid", json!(self.target.0));
        publish("window_id", json!(self.target.1));
        publish("hint", json!(self.hint()));
        publish("warning", json!(self.caution));
        if let Some(kind) = self.escalation {
            let next = json!({"recommended": way(kind).0, "reason": self.detail});
            publish("escalation", next);
        }
        if let Some(at) = self.at {
            publish("window_point", json!(at.window));
            publish("screen_point", json!(at.screen));
        }
        fields
    }
}

/// The one sentence: the code, the cause, the point, what was sent, the way on.
impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let detail = self.detail.trim_end_matches('.');
        if self.code == RefusalCode::OperationFailed {
            write!(f, "{detail}.")?;
        } else {
            write!(f, "{}: {detail}.", self.code.as_str())?;
        }
        if let Some(PixelPoint { window, screen }) = self.at {
            write!(f, " [window_point={window:?}")?;
            if let Some(screen) = screen {
                write!(f, " screen_point={screen:?}")?;
            }
            f.write_str("]")?;
        }
        match self.effect {
            Effect::Refused => f.write_str(" Nothing was done.")?,
            Effect::Failed => {}
            Effect::Uncertain => f.write_str(
                " It may have taken effect: read the target again before you repeat it.",
            )?,
        }
        match self.hint() {
            Some(hint) => write!(f, " {hint}"),
            None => Ok(()),
        }
    }
}

impl From<Refusal> for ToolResult {
    fn from(refusal: Refusal) -> Self {
        let fault = match refusal {
            Refusal::Stale(refusal) => return (*refusal).into(),
            Refusal::Fault(fault) => *fault,
        };
        let text = fault.to_string();
        let mut result = Self::error(text.clone()).with_structured(fault.fields(&text));
        let beside = fault.caution.map(|caution| format!("Warning: {caution}."));
        result.content.extend(beside.map(Content::text));
        result.action_record = fault.sent.map(|sent| *sent);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        element_token::ResolvedElement, observations::Observations, snapshot_test_support::Payload,
    };

    fn wire(refusal: impl Into<Refusal>) -> Value {
        serde_json::to_value(ToolResult::from(refusal.into())).unwrap()
    }

    #[test]
    fn a_background_refusal_is_recorded_as_a_refusal() {
        let refusal = Refusal::background("the control reads the live keyboard");
        assert_eq!(refusal.code(), "background_unavailable");
        let published = &wire(refusal)["structuredContent"];
        assert_eq!(published["effect"], "refused");
        assert_eq!(published["escalation"]["recommended"], "foreground");
        let record = ActionExecutionRecord::from_legacy(
            "press_key",
            &json!({"pid": 1, "window_id": 2, "key": "f5", "delivery_mode": "background"}),
            published,
        )
        .expect("a background refusal normalizes");
        let public = record.public_result().expect("a refusal projects");
        assert_eq!(public.effect, cua_driver_contract::ActionEffect::Refused);
        let code = public.error.map(|error| error.code);
        assert_eq!(code.as_deref(), Some("background_unavailable"));
    }

    /// The typed refusal and the one core writes itself are the same.
    #[test]
    fn a_stale_token_keeps_the_envelope_the_store_gives_it() {
        let store = Observations::<Payload>::new();
        let args = json!({"element_token": "s00000001:2"});
        let refused = |result: Result<ResolvedElement<usize>, ToolResult>| {
            serde_json::to_value(result.err().unwrap()).unwrap()
        };
        let expected = refused(store.resolve(42, &args));
        let typed = Refusal::from(store.locate(42, &args).err().unwrap());
        assert_eq!(typed.code(), "stale_element_token");
        assert_eq!(typed.to_string(), expected["content"][0]["text"]);
        assert_eq!(wire(typed), expected);
    }

    #[test]
    fn one_sentence_names_the_cause_the_point_the_effect_and_the_way_on() {
        let refusal = Refusal::new(RefusalCode::StaleElementToken, "AXPress returned -25202")
            .reason("gone")
            .target(4, 9)
            .at(PixelPoint {
                window: (1, 2),
                screen: Some((3, 4)),
            })
            .beside("the pointer stayed");
        let shown = wire(refusal);
        assert_eq!(
            shown["content"][0]["text"],
            "stale_element_token: AXPress returned -25202. [window_point=(1, 2) \
             screen_point=(3, 4)] Nothing was done. Call get_window_state again and act on the \
             new snapshot."
        );
        assert_eq!(shown["content"][1]["text"], "Warning: the pointer stayed.");
        let facts = &shown["structuredContent"];
        assert_eq!((&facts["pid"], &facts["window_id"]), (&json!(4), &json!(9)));
        assert_eq!(
            (&facts["reason"], &facts["warning"]),
            (&json!("gone"), &json!("the pointer stayed"))
        );
        assert_eq!(facts["screen_point"], json!([3, 4]));
        assert_eq!(facts["refusal"]["code"], facts["code"]);
    }

    #[test]
    fn input_that_may_have_landed_is_never_called_refused() {
        let facts = Refusal::uncertain("the connection ended").fields();
        assert_eq!(
            (&facts["effect"], &facts["status"]),
            (&json!("unknown"), &json!("failed"))
        );
        assert!(Refusal::uncertain("x")
            .to_string()
            .contains("may have taken effect"));
    }

    #[test]
    fn an_error_shows_its_outer_message_or_the_refusal_it_carries() {
        let hidden = anyhow::anyhow!("inner").context("Capture error: outer");
        assert_eq!(Refusal::from(hidden).to_string(), "Capture error: outer.");
        let carried = anyhow::Error::new(Refusal::background("no route"));
        assert!(Refusal::from(carried).is(RefusalCode::BackgroundUnavailable));
        let locked = format!("{}: tty2", screen_lock::SCREEN_LOCKED_CODE);
        assert!(Refusal::from(anyhow::Error::msg(locked)).is(RefusalCode::ScreenLocked));
    }

    #[test]
    fn the_exact_target_decision_keeps_its_own_code_as_the_reason() {
        let gate = |code| {
            Refusal::gate(&BackgroundRefusal {
                code,
                reason: "why".into(),
                advice: None,
            })
        };
        assert!(gate("window_not_found").is(RefusalCode::WindowNotFound));
        let key = gate("window_not_key");
        assert!(key.is(RefusalCode::BackgroundUnavailable));
        assert_eq!(key.fault().unwrap().reason, Some("window_not_key"));
    }

    #[test]
    fn a_code_reads_the_same_alone_and_in_json() {
        for code in [
            RefusalCode::InvalidArguments,
            RefusalCode::BackgroundUipiBlocked,
        ] {
            assert_eq!(json!(code), code.as_str());
        }
    }
}
