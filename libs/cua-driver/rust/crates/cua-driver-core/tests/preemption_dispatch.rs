// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Human preemption at the dispatch seam and inside `run_steps`.
//!
//! The controller is armed for the whole process, so this lives in its own
//! test binary and its tests take turns.

use cua_driver_core::authorization::PermissionMode;
use cua_driver_core::browser::{
    register_browser_tools, view_params, BrowserChild, BrowserClassification, BrowserEngine,
    BrowserPlatform, BrowserProcess, BrowserProduct, CdpConnection, NativeWindow,
    ProcessFingerprint, Rect,
};
use cua_driver_core::desktop_state::{
    self, check_abort, desktop, outside_stop, stoppable, Dispatch, Event, Window,
};
use cua_driver_core::preemption::{
    self, monotonic_now_ms, PhysicalEventKind, PhysicalInputEvent, PreemptionConfig,
    PreemptionController, AGENT_EVENT_SOURCE_USER_DATA, MACOS_KEYCODE_ESCAPE,
};
use cua_driver_core::protocol::ToolResult;
use cua_driver_core::session_authorization::{
    EffectiveAuthorizationContext, SessionAuthorizationRegistry, SessionModeCeiling,
};
use cua_driver_core::tool::{Tool, ToolDef, ToolRegistry};
use serde_json::{json, Value};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

type Act = Pin<Box<dyn Future<Output = ()> + Send>>;
/// What else happens while a tool runs, once.
type During = Arc<Mutex<Option<Act>>>;

struct Stub {
    def: ToolDef,
    calls: Arc<AtomicUsize>,
    during: During,
}

#[async_trait::async_trait]
impl Tool for Stub {
    fn def(&self) -> &ToolDef {
        &self.def
    }

    async fn invoke(&self, _args: Value) -> ToolResult {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let during = self.during.lock().unwrap().take();
        if let Some(act) = during {
            act.await;
        }
        ToolResult::text("Posted")
    }
}

fn unrestricted_context() -> Arc<EffectiveAuthorizationContext> {
    let ceiling = SessionModeCeiling::for_trusted_sessions(
        [PermissionMode::Unrestricted],
        true,
        Duration::from_secs(60),
        Duration::from_secs(30),
    )
    .unwrap();
    SessionAuthorizationRegistry::with_ceiling(ceiling)
        .compatibility_context(PermissionMode::Unrestricted, None)
        .unwrap()
}

/// One runtime: every call through it carries the same authorization context.
#[derive(Clone)]
struct Harness {
    registry: Arc<ToolRegistry>,
    context: Arc<EffectiveAuthorizationContext>,
    clicks: Arc<AtomicUsize>,
    /// Browser commands, app launches and app exits.
    others: Arc<AtomicUsize>,
    during_click: During,
    during_read: During,
    during_launch: During,
}

fn harness() -> Harness {
    let mut registry = ToolRegistry::new();
    registry.register_session_tools();
    let clicks = Arc::new(AtomicUsize::new(0));
    let others = Arc::new(AtomicUsize::new(0));
    let [during_click, during_read, during_launch]: [During; 3] = Default::default();
    for (name, calls, during) in [
        ("click", clicks.clone(), &during_click),
        ("get_window_state", Arc::default(), &during_read),
        ("get_desktop_state", Arc::default(), &During::default()),
        ("browser_prepare", others.clone(), &During::default()),
        ("browser_cdp", others.clone(), &During::default()),
        ("launch_app", others.clone(), &during_launch),
        ("kill_app", others.clone(), &During::default()),
    ] {
        registry.register(Box::new(Stub {
            def: ToolDef {
                name: name.to_owned(),
                description: "stub".to_owned(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "pid": {"type": "integer"},
                        "window_id": {"type": "integer"},
                        "session": {"type": "string"},
                        "metadata_only": {"type": "string"},
                        "max_image_dimension": {"type": "integer"},
                        "x": {"type": "number"},
                        "y": {"type": "number"},
                    },
                }),
                read_only: name.starts_with("get_"),
                destructive: false,
                idempotent: false,
                open_world: false,
            },
            calls,
            during: during.clone(),
        }));
    }
    let registry = Arc::new(registry);
    registry.init_self_weak();
    Harness {
        registry,
        context: unrestricted_context(),
        clicks,
        others,
        during_click,
        during_read,
        during_launch,
    }
}

fn set(during: &During, act: impl Future<Output = ()> + Send + 'static) {
    *during.lock().unwrap() = Some(Box::pin(act));
}

async fn call(h: &Harness, tool: &str, args: Value) -> ToolResult {
    h.registry
        .invoke_with_context(tool, args, h.context.clone())
        .await
}

fn code(result: &ToolResult) -> Option<String> {
    result.structured_content.as_ref()?["code"]
        .as_str()
        .map(str::to_owned)
}

/// Quiet periods short enough to wait out in a test.
fn arm() -> Arc<PreemptionController> {
    arm_with_quiet_period(40)
}

fn arm_with_quiet_period(quiet_ms: u64) -> Arc<PreemptionController> {
    let controller = Arc::new(PreemptionController::new(
        PreemptionConfig {
            pointer_quiet_period_ms: quiet_ms,
            keyboard_quiet_period_ms: quiet_ms,
            click_quiet_period_ms: quiet_ms,
            double_escape_window_ms: 400,
        },
        None,
    ));
    preemption::arm(controller.clone());
    controller
}

fn human(kind: PhysicalEventKind) -> PhysicalInputEvent {
    PhysicalInputEvent {
        kind,
        source_user_data: 0,
        timestamp_ms: monotonic_now_ms(),
    }
}

fn escape() -> PhysicalInputEvent {
    human(PhysicalEventKind::KeyDown {
        keycode: MACOS_KEYCODE_ESCAPE,
        is_autorepeat: false,
    })
}

fn double_escape(controller: &PreemptionController) {
    controller.record_physical_event(escape());
    controller.record_physical_event(escape());
}

async fn quiet() {
    tokio::time::sleep(Duration::from_millis(80)).await;
}

fn window(session: &str) -> Value {
    json!({"pid": 42, "window_id": 7, "session": session})
}

fn pixel(session: &str) -> Value {
    json!({"pid": 42, "window_id": 7, "session": session, "x": 5, "y": 6})
}

#[tokio::test]
async fn dispatch_is_unchanged_when_preemption_is_not_armed() {
    let _turn = TURN.lock().await;
    preemption::disarm();
    let h = harness();
    let result = call(&h, "click", pixel("unarmed")).await;
    assert_ne!(result.is_error, Some(true), "{result:?}");
    assert_eq!(h.clicks.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn an_action_is_refused_while_the_person_is_busy_and_sent_once_they_are_quiet() {
    let _turn = TURN.lock().await;
    let controller = arm();
    let h = harness();

    controller.record_physical_event(human(PhysicalEventKind::KeyOther));
    let refused = call(&h, "click", window("busy")).await;
    assert_eq!(code(&refused).as_deref(), Some("human_preempted"));
    assert_eq!(h.clicks.load(Ordering::SeqCst), 0, "nothing was sent");

    // A read is never refused.
    let read = call(&h, "get_window_state", window("busy")).await;
    assert_ne!(read.is_error, Some(true), "{read:?}");

    quiet().await;
    let sent = call(&h, "click", window("busy")).await;
    assert_ne!(sent.is_error, Some(true), "{sent:?}");
    assert_eq!(h.clicks.load(Ordering::SeqCst), 1);
    preemption::disarm();
}

#[tokio::test]
async fn a_pixel_action_needs_a_read_taken_after_the_interruption() {
    let _turn = TURN.lock().await;
    let controller = arm();
    let h = harness();

    controller.record_physical_event(human(PhysicalEventKind::PointerMove));
    quiet().await;
    let refused = call(&h, "click", pixel("pixels")).await;
    assert_eq!(
        code(&refused).as_deref(),
        Some("reobserve_required_after_interruption")
    );
    assert_eq!(h.clicks.load(Ordering::SeqCst), 0);

    call(&h, "get_window_state", window("pixels")).await;
    let sent = call(&h, "click", pixel("pixels")).await;
    assert_ne!(sent.is_error, Some(true), "{sent:?}");
    assert_eq!(h.clicks.load(Ordering::SeqCst), 1);
    preemption::disarm();
}

#[tokio::test]
async fn the_drivers_own_events_do_not_stop_its_batch() {
    let _turn = TURN.lock().await;
    let controller = arm();
    let h = harness();
    let own = controller.clone();
    set(&h.during_click, async move {
        own.record_physical_event(PhysicalInputEvent {
            kind: PhysicalEventKind::ClickOrScroll,
            source_user_data: AGENT_EVENT_SOURCE_USER_DATA,
            timestamp_ms: monotonic_now_ms(),
        });
    });

    let batch = call(
        &h,
        "run_steps",
        json!({"session": "own", "steps": [
            {"tool": "click", "args": {"pid": 42, "window_id": 7}},
            {"tool": "click", "args": {"pid": 42, "window_id": 7}},
        ]}),
    )
    .await;
    assert_ne!(batch.is_error, Some(true), "{batch:?}");
    assert_eq!(h.clicks.load(Ordering::SeqCst), 2);
    preemption::disarm();
}

#[tokio::test]
async fn physical_input_during_a_step_stops_the_batch_before_the_next_one() {
    let _turn = TURN.lock().await;
    let controller = arm();
    let h = harness();
    let person = controller.clone();
    set(&h.during_click, async move {
        person.record_physical_event(human(PhysicalEventKind::PointerMove));
    });

    let batch = call(
        &h,
        "run_steps",
        json!({"session": "moved", "steps": [
            {"tool": "click", "args": {"pid": 42, "window_id": 7}},
            {"tool": "click", "args": {"pid": 42, "window_id": 7}},
            {"tool": "click", "args": {"pid": 42, "window_id": 7}},
        ]}),
    )
    .await;
    assert_eq!(batch.is_error, Some(true));
    assert_eq!(
        h.clicks.load(Ordering::SeqCst),
        1,
        "only the first step ran"
    );
    let report = batch.structured_content.unwrap();
    assert_eq!(report["executed"], 2, "{report}");
    assert_eq!(report["failed_step"], 1, "{report}");
    assert_eq!(report["steps"][1]["phase"], "preempted", "{report}");
    assert_eq!(report["steps"][1]["code"], "human_preempted", "{report}");
    preemption::disarm();
}

#[tokio::test]
async fn a_double_escape_stops_the_batch_and_holds_until_the_session_reads_again() {
    let _turn = TURN.lock().await;
    let controller = arm();
    let h = harness();
    let person = controller.clone();
    set(&h.during_click, async move {
        double_escape(&person);
    });

    let batch = call(
        &h,
        "run_steps",
        json!({"session": "stop", "steps": [
            {"tool": "click", "args": {"pid": 42, "window_id": 7}},
            {"tool": "click", "args": {"pid": 42, "window_id": 7}},
        ]}),
    )
    .await;
    assert_eq!(batch.is_error, Some(true));
    assert_eq!(h.clicks.load(Ordering::SeqCst), 1);
    let report = batch.structured_content.unwrap();
    assert_eq!(
        report["steps"][1]["code"], "double_escape_abort",
        "{report}"
    );
    assert_eq!(report["steps"][1]["retryable"], false, "{report}");

    // A native send still in flight is vetoed at its next event.
    assert!(controller.kill_switch_engaged());
    assert!(Dispatch::current().admit().is_err());

    // Waiting does not lift it.
    quiet().await;
    let refused = call(&h, "click", window("stop")).await;
    assert_eq!(code(&refused).as_deref(), Some("double_escape_abort"));
    assert_eq!(h.clicks.load(Ordering::SeqCst), 1);

    // Told, then a fresh read: the session may act again.
    call(&h, "get_window_state", window("stop")).await;
    assert!(!controller.kill_switch_engaged());
    assert!(Dispatch::current().admit().is_ok());
    let sent = call(&h, "click", pixel("stop")).await;
    assert_ne!(sent.is_error, Some(true), "{sent:?}");
    assert_eq!(h.clicks.load(Ordering::SeqCst), 2);
    preemption::disarm();
}

/// Be refused for the stop, then read the window: what clears it for a caller.
async fn told_then_read(h: &Harness, args: Value) {
    let refused = call(h, "click", args.clone()).await;
    assert_eq!(code(&refused).as_deref(), Some("double_escape_abort"));
    let read = call(h, "get_window_state", args).await;
    assert_ne!(read.is_error, Some(true), "{read:?}");
}

#[tokio::test]
async fn another_session_reading_does_not_resume_input_the_person_stopped() {
    let _turn = TURN.lock().await;
    let controller = arm();
    let h = harness();
    let (person, other) = (controller.clone(), h.clone());
    let sends = Arc::new(Mutex::new(Vec::new()));
    let seen = sends.clone();
    set(&h.during_click, async move {
        let admit = || {
            seen.lock()
                .unwrap()
                .push(Dispatch::current().admit().is_ok())
        };
        admit();
        double_escape(&person);
        admit();
        quiet().await;
        // A different request, from a different session.
        tokio::spawn(async move { told_then_read(&other, window("other")).await })
            .await
            .unwrap();
        assert!(!person.kill_switch_engaged());
        admit();
    });
    call(&h, "click", window("dragging")).await;
    assert_eq!(*sends.lock().unwrap(), [true, false, false]);

    // The next request of a session that was cleared sends again.
    let seen = sends.clone();
    set(&h.during_click, async move {
        seen.lock()
            .unwrap()
            .push(Dispatch::current().admit().is_ok());
    });
    call(&h, "click", window("other")).await;
    assert_eq!(*sends.lock().unwrap(), [true, false, false, true]);
    preemption::disarm();
}

#[tokio::test]
async fn a_stopped_request_dispatches_no_further_action() {
    let _turn = TURN.lock().await;
    let controller = arm();
    let h = harness();
    let (person, nested) = (controller.clone(), h.clone());
    let codes = Arc::new(Mutex::new(Vec::new()));
    let seen = codes.clone();
    set(&h.during_click, async move {
        double_escape(&person);
        quiet().await;
        // The same session is cleared through another request.
        let session = nested.clone();
        tokio::spawn(async move { told_then_read(&session, window("nesting")).await })
            .await
            .unwrap();
        // Admitted, it would wait for the lane its own request holds.
        let again = nested.registry.invoke("click", window("nesting"));
        let refused = tokio::time::timeout(Duration::from_secs(5), again).await;
        seen.lock()
            .unwrap()
            .push(refused.ok().as_ref().and_then(code));
    });
    call(&h, "click", window("nesting")).await;
    assert_eq!(
        *codes.lock().unwrap(),
        [Some("double_escape_abort".to_owned())]
    );
    assert_eq!(h.clicks.load(Ordering::SeqCst), 1, "only the outer one");

    let sent = call(&h, "click", window("nesting")).await;
    assert_ne!(sent.is_error, Some(true), "{sent:?}");
    preemption::disarm();
}

#[tokio::test]
async fn a_double_escape_stops_a_click_burst_its_target_already_took_focus_from() {
    let _turn = TURN.lock().await;
    let controller = arm();
    let h = harness();
    let person = controller.clone();
    let presses = Arc::new(Mutex::new(Vec::new()));
    let seen = presses.clone();
    set(&h.during_click, async move {
        // The first press made the target activate itself, which ends the
        // loan but not the burst.
        let dispatch = Dispatch::current();
        desktop().publish(Event::Focus(Window { id: 7, pid: 42 }));
        dispatch.interrupt("focus moved away from the guarded window");
        let press = || dispatch.admit_press(1, 7, 5, || (true, 7)).is_ok();
        let before = press();
        double_escape(&person);
        seen.lock().unwrap().extend([before, press()]);
    });
    call(&h, "click", window("burst")).await;
    assert_eq!(*presses.lock().unwrap(), [true, false]);
    preemption::disarm();
}

#[tokio::test]
async fn an_action_that_waited_for_its_lane_yields_to_the_person() {
    let _turn = TURN.lock().await;
    let controller = arm_with_quiet_period(30_000);
    let h = harness();
    let (person, queued) = (controller.clone(), h.clone());
    let waiting = Arc::new(Mutex::new(None));
    let slot = waiting.clone();
    set(&h.during_click, async move {
        *slot.lock().unwrap() = Some(tokio::spawn(async move {
            call(&queued, "click", window("queued")).await
        }));
        tokio::time::sleep(Duration::from_millis(100)).await;
        person.record_physical_event(human(PhysicalEventKind::KeyOther));
    });
    let first = call(&h, "click", window("first")).await;
    assert_ne!(first.is_error, Some(true), "{first:?}");
    let waiting = waiting.lock().unwrap().take().unwrap();
    let refused = waiting.await.unwrap();
    assert_eq!(code(&refused).as_deref(), Some("human_preempted"));
    assert_eq!(
        h.clicks.load(Ordering::SeqCst),
        1,
        "only the first was sent"
    );
    preemption::disarm();
}

#[tokio::test]
async fn runtimes_using_the_same_label_or_none_do_not_clear_each_other() {
    let _turn = TURN.lock().await;
    for session in [json!("agent"), Value::Null] {
        let args = || {
            let mut args = json!({"pid": 42, "window_id": 7});
            if !session.is_null() {
                args["session"] = session.clone();
            }
            args
        };
        let controller = arm();
        let (one, two) = (harness(), harness());
        double_escape(&controller);
        quiet().await;
        told_then_read(&one, args()).await;
        let sent = call(&one, "click", args()).await;
        assert_ne!(sent.is_error, Some(true), "{session}: {sent:?}");

        let refused = call(&two, "click", args()).await;
        assert_eq!(
            code(&refused).as_deref(),
            Some("double_escape_abort"),
            "{session}"
        );
        assert_eq!(two.clicks.load(Ordering::SeqCst), 0, "{session}");
    }
    preemption::disarm();
}

#[tokio::test]
async fn a_session_started_again_under_an_old_label_knows_nothing() {
    let _turn = TURN.lock().await;
    let controller = arm();
    let h = harness();
    double_escape(&controller);
    quiet().await;
    told_then_read(&h, window("again")).await;
    let sent = call(&h, "click", window("again")).await;
    assert_ne!(sent.is_error, Some(true), "{sent:?}");
    for tool in ["end_session", "start_session"] {
        let result = call(&h, tool, json!({"session": "again"})).await;
        assert_ne!(result.is_error, Some(true), "{tool}: {result:?}");
    }
    let refused = call(&h, "click", window("again")).await;
    assert_eq!(code(&refused).as_deref(), Some("double_escape_abort"));
    preemption::disarm();
}

#[tokio::test]
async fn a_stopped_request_cannot_clear_the_stop_with_its_own_read() {
    let _turn = TURN.lock().await;
    let controller = arm();
    let h = harness();
    let (person, nested) = (controller.clone(), h.clone());
    set(&h.during_click, async move {
        double_escape(&person);
        quiet().await;
        for tool in ["click", "get_window_state"] {
            nested.registry.invoke(tool, window("nesting")).await;
        }
    });
    call(&h, "click", window("nesting")).await;
    let refused = call(&h, "click", window("nesting")).await;
    assert_eq!(code(&refused).as_deref(), Some("double_escape_abort"));
    assert_eq!(h.clicks.load(Ordering::SeqCst), 1, "only the outer one");
    preemption::disarm();
}

#[tokio::test]
async fn a_read_already_running_when_the_caller_is_told_does_not_clear_the_stop() {
    let _turn = TURN.lock().await;
    let controller = arm();
    let h = harness();
    double_escape(&controller);
    quiet().await;
    let session = h.clone();
    set(&h.during_read, async move {
        tokio::spawn(async move {
            let refused = call(&session, "click", window("racing")).await;
            assert_eq!(code(&refused).as_deref(), Some("double_escape_abort"));
        })
        .await
        .unwrap();
    });
    call(&h, "get_window_state", window("racing")).await;
    assert!(controller.kill_switch_engaged());
    told_then_read(&h, window("racing")).await;
    let sent = call(&h, "click", window("racing")).await;
    assert_ne!(sent.is_error, Some(true), "{sent:?}");
    preemption::disarm();
}

#[tokio::test]
async fn sessions_that_are_one_caller_are_told_and_cleared_together() {
    let _turn = TURN.lock().await;
    let controller = arm();
    let h = harness();
    double_escape(&controller);
    quiet().await;
    let agent = || Dispatch::current().with_preemption_caller("agent".into());
    let refused = agent().scope(call(&h, "click", window("lookup"))).await;
    assert_eq!(code(&refused).as_deref(), Some("double_escape_abort"));
    // A viewer's read, outside the shared caller, answers nothing for it.
    call(&h, "get_window_state", window("preview")).await;
    assert!(controller.kill_switch_engaged());
    let read = call(&h, "get_window_state", window("actor"));
    assert_ne!(agent().scope(read).await.is_error, Some(true));
    let sent = agent().scope(call(&h, "click", window("lookup"))).await;
    assert_ne!(sent.is_error, Some(true), "{sent:?}");

    // The same session outside the shared caller was told nothing.
    let refused = call(&h, "click", window("actor")).await;
    assert_eq!(code(&refused).as_deref(), Some("double_escape_abort"));

    // Nor was a later caller that takes the name of one that ended.
    preemption::forget_caller("agent");
    let refused = agent().scope(call(&h, "click", window("lookup"))).await;
    assert_eq!(code(&refused).as_deref(), Some("double_escape_abort"));
    preemption::disarm();
}

#[tokio::test]
async fn a_connection_is_told_itself_though_it_shares_a_session_name() {
    let _turn = TURN.lock().await;
    let controller = arm();
    let h = harness();
    double_escape(&controller);
    quiet().await;
    let from = |connection: &'static str, tool: &'static str| {
        let mut args = window("shared");
        cua_driver_core::tool_args::apply_session_identity(&mut args, Some(connection));
        let evidence =
            cua_driver_core::tool::TrustedInvocationEvidence::extract_from_adapter_args(&mut args);
        let context = h.context.clone();
        h.registry
            .invoke_with_context_and_evidence(tool, args, context, evidence)
    };
    let refused = from("first", "click").await;
    assert_eq!(code(&refused).as_deref(), Some("double_escape_abort"));
    // What the first connection was told, the second was not.
    let read = from("second", "get_window_state").await;
    assert_ne!(read.is_error, Some(true), "{read:?}");
    let refused = from("second", "click").await;
    assert_eq!(code(&refused).as_deref(), Some("double_escape_abort"));
    assert_eq!(h.clicks.load(Ordering::SeqCst), 0);

    let read = from("second", "get_window_state").await;
    assert_ne!(read.is_error, Some(true), "{read:?}");
    let sent = from("second", "click").await;
    assert_ne!(sent.is_error, Some(true), "{sent:?}");
    preemption::disarm();
}

#[tokio::test]
async fn reading_only_desktop_metadata_is_not_seeing_the_window_again() {
    let _turn = TURN.lock().await;
    let controller = arm();
    let h = harness();
    let metadata = || async {
        for args in [
            json!({"session": "metadata", "metadata_only": "pointer"}),
            json!({"session": "metadata", "metadata_only": "display"}),
            // The size of a screenshot nobody takes.
            json!({"session": "metadata", "metadata_only": "pointer", "max_image_dimension": 64}),
        ] {
            let read = call(&h, "get_desktop_state", args).await;
            assert_ne!(read.is_error, Some(true), "{read:?}");
        }
    };

    controller.record_physical_event(human(PhysicalEventKind::PointerMove));
    quiet().await;
    metadata().await;
    let refused = call(&h, "click", pixel("metadata")).await;
    assert_eq!(
        code(&refused).as_deref(),
        Some("reobserve_required_after_interruption")
    );

    double_escape(&controller);
    quiet().await;
    for _ in 0..2 {
        let refused = call(&h, "click", pixel("metadata")).await;
        assert_eq!(code(&refused).as_deref(), Some("double_escape_abort"));
        metadata().await;
        assert!(controller.kill_switch_engaged());
    }
    assert_eq!(h.clicks.load(Ordering::SeqCst), 0);

    // A read that shows the desktop does count.
    let read = call(&h, "get_desktop_state", json!({"session": "metadata"})).await;
    assert_ne!(read.is_error, Some(true), "{read:?}");
    let sent = call(&h, "click", pixel("metadata")).await;
    assert_ne!(sent.is_error, Some(true), "{sent:?}");
    preemption::disarm();
}

#[tokio::test]
async fn a_blocked_worker_of_a_stopped_request_stays_stopped() {
    let _turn = TURN.lock().await;
    let controller = arm();
    let h = harness();
    let (person, other) = (controller.clone(), h.clone());
    let checks = Arc::new(Mutex::new(Vec::new()));
    let seen = checks.clone();
    set(&h.during_click, async move {
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let (ready, started) = tokio::sync::oneshot::channel();
        // A worker stuck in a native call when the person presses Escape.
        let worker = desktop_state::spawn_blocking(move || {
            let before = check_abort().is_ok();
            ready.send(()).unwrap();
            wait.recv().unwrap();
            // What the request opened is still closed, on any thread.
            let cleanup = outside_stop(|| {
                let context = Dispatch::current();
                let hop = std::thread::spawn(move || context.run(|| check_abort().is_ok()));
                check_abort().is_ok() && hop.join().unwrap()
            });
            [
                before,
                check_abort().is_ok(),
                cleanup,
                check_abort().is_ok(),
            ]
        });
        started.await.unwrap();
        double_escape(&person);
        quiet().await;
        tokio::spawn(async move { told_then_read(&other, window("other")).await })
            .await
            .unwrap();
        assert!(!person.kill_switch_engaged());
        go.send(()).unwrap();
        let results = worker.await.unwrap();
        seen.lock().unwrap().extend(results);
    });
    call(&h, "click", window("blocked")).await;
    assert_eq!(*checks.lock().unwrap(), [true, false, true, false]);
    preemption::disarm();
}

#[tokio::test]
async fn work_with_no_request_is_held_back_only_while_the_stop_lasts() {
    let _turn = TURN.lock().await;
    let controller = arm();
    let h = harness();
    double_escape(&controller);
    assert!(check_abort().is_err());
    assert!(outside_stop(check_abort).is_ok());
    quiet().await;
    told_then_read(&h, window("reader")).await;
    assert!(check_abort().is_ok());
    preemption::disarm();
}

fn page(session: &str, method: &str, params: Value) -> Value {
    json!({"session": session, "target_id": "t", "tab_id": "p", "method": method, "params": params})
}

/// Calls that act on a browser or an app, but not on the desktop.
fn browser_and_app_calls(session: &str) -> [(&'static str, Value); 4] {
    [
        ("browser_prepare", json!({"session": session})),
        (
            "browser_cdp",
            page(session, "Page.navigate", json!({"url": "about:blank"})),
        ),
        ("launch_app", json!({"session": session, "name": "Notes"})),
        ("kill_app", json!({"session": session, "pid": 42})),
    ]
}

#[tokio::test]
async fn browser_and_app_calls_stop_on_a_double_escape_but_not_for_a_busy_person() {
    let _turn = TURN.lock().await;
    let controller = arm_with_quiet_period(60_000);
    let h = harness();

    controller.record_physical_event(human(PhysicalEventKind::PointerMove));
    for (tool, args) in browser_and_app_calls("apps") {
        let sent = call(&h, tool, args).await;
        assert_ne!(sent.is_error, Some(true), "{tool}: {sent:?}");
    }
    assert_eq!(h.others.load(Ordering::SeqCst), 4);

    double_escape(&controller);
    for (tool, args) in browser_and_app_calls("apps") {
        let refused = call(&h, tool, args).await;
        assert_eq!(
            code(&refused).as_deref(),
            Some("double_escape_abort"),
            "{tool}"
        );
    }
    assert_eq!(h.others.load(Ordering::SeqCst), 4);

    // Letting go of a button on a page still goes out.
    let up = page(
        "apps",
        "Input.dispatchMouseEvent",
        json!({"type": "mouseReleased"}),
    );
    let sent = call(&h, "browser_cdp", up).await;
    assert_ne!(sent.is_error, Some(true), "{sent:?}");
    assert!(controller.kill_switch_engaged());
    preemption::disarm();
}

#[tokio::test]
async fn reading_a_page_lifts_the_stop_but_does_not_vouch_for_the_screen() {
    let _turn = TURN.lock().await;
    let controller = arm();
    let h = harness();
    double_escape(&controller);
    quiet().await;

    let navigate = || page("web", "Page.navigate", json!({"url": "about:blank"}));
    let view = || page("web", "Runtime.evaluate", view_params(None));
    // A read before the caller was told lifts nothing.
    call(&h, "browser_cdp", view()).await;
    let refused = call(&h, "browser_cdp", navigate()).await;
    assert_eq!(code(&refused).as_deref(), Some("double_escape_abort"));

    let read = call(&h, "browser_cdp", view()).await;
    assert_ne!(read.is_error, Some(true), "{read:?}");
    let sent = call(&h, "browser_cdp", navigate()).await;
    assert_ne!(sent.is_error, Some(true), "{sent:?}");

    let refused = call(&h, "click", pixel("web")).await;
    assert_eq!(
        code(&refused).as_deref(),
        Some("reobserve_required_after_interruption")
    );
    preemption::disarm();
}

#[tokio::test]
async fn a_launch_that_was_running_stays_stopped() {
    let _turn = TURN.lock().await;
    let controller = arm();
    let h = harness();
    let (person, other) = (controller.clone(), h.clone());
    let checks = Arc::new(Mutex::new(Vec::new()));
    let seen = checks.clone();
    set(&h.during_launch, async move {
        let check = || seen.lock().unwrap().push(check_abort().is_ok());
        check();
        double_escape(&person);
        quiet().await;
        tokio::spawn(async move { told_then_read(&other, window("other")).await })
            .await
            .unwrap();
        assert!(!person.kill_switch_engaged());
        check();
    });
    call(&h, "launch_app", json!({"session": "launching"})).await;
    assert_eq!(*checks.lock().unwrap(), [true, false]);
    preemption::disarm();
}

/// A DevTools socket that reads nothing until told to, then hands over the
/// method of every command it got.
async fn slow_browser() -> (
    String,
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::mpsc::UnboundedReceiver<String>,
) {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "ws://127.0.0.1:{}/devtools/browser/test",
        listener.local_addr().unwrap().port()
    );
    let (go, wait) = tokio::sync::oneshot::channel::<()>();
    let (seen, methods) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let unbounded = WebSocketConfig {
            max_frame_size: None,
            max_message_size: None,
            ..Default::default()
        };
        let accept = tokio_tungstenite::accept_async_with_config(stream, Some(unbounded));
        let mut socket = accept.await.unwrap();
        let _ = wait.await;
        while let Some(Ok(frame)) = socket.next().await {
            if let Ok(text) = frame.into_text() {
                let command: Value = serde_json::from_str(&text).unwrap_or_default();
                let method = command["method"].as_str().unwrap_or_default();
                let _ = seen.send(method.to_owned());
            }
        }
    });
    (url, go, methods)
}

#[tokio::test]
async fn a_queued_browser_command_of_a_stopped_request_is_never_written() {
    let _turn = TURN.lock().await;
    let controller = arm();
    let h = harness();
    let (url, go, mut methods) = slow_browser().await;
    let cdp = Arc::new(CdpConnection::connect(&url).await.unwrap());
    let limit = Duration::from_millis(200);

    // More than the socket buffers, so it holds the writer until it is read.
    let writer = cdp.clone();
    let blocking = tokio::spawn(async move {
        let params = json!({"padding": "x".repeat(32 << 20)});
        writer
            .call_with_timeout(None, "Blocking", params, limit)
            .await
    });
    quiet().await;

    let commands = [
        ("Page.navigate", json!({})),
        ("Input.dispatchMouseEvent", json!({"type": "mouseReleased"})),
        ("Page.captureScreenshot", json!({})),
    ];
    let queued = commands.map(|(method, params)| {
        let cdp = cdp.clone();
        tokio::spawn(stoppable(async move {
            let sent = cdp.call_for_caller(None, method, params, limit).await;
            sent.unwrap_err().to_string()
        }))
    });
    quiet().await;
    double_escape(&controller);
    quiet().await;
    told_then_read(&h, window("other")).await;
    assert!(!controller.kill_switch_engaged());
    go.send(()).unwrap();

    let [navigate, release, screenshot] = queued;
    let stopped = navigate.await.unwrap();
    assert!(stopped.contains("Escape twice"), "{stopped}");
    // The release and the read were written, and nobody answers here.
    assert!(release.await.unwrap().contains("timed out"));
    assert!(screenshot.await.unwrap().contains("timed out"));
    let _ = blocking.await.unwrap();
    drop(cdp);
    let mut written = Vec::new();
    while let Some(method) = methods.recv().await {
        written.push(method);
    }
    assert_eq!(
        written,
        [
            "Blocking",
            "Input.dispatchMouseEvent",
            "Page.captureScreenshot"
        ]
    );
    preemption::disarm();
}

/// A machine whose person presses Escape twice while the driver looks around.
struct Interrupted {
    profile: std::path::PathBuf,
    port: u16,
    launches: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl BrowserPlatform for Interrupted {
    fn executables(&self) -> Vec<std::path::PathBuf> {
        double_escape(&preemption::armed().unwrap());
        vec![std::env::current_exe().unwrap()]
    }

    fn default_profile(&self, _: BrowserProduct) -> Option<std::path::PathBuf> {
        Some(self.profile.clone())
    }

    async fn process(&self, _: i64) -> Option<BrowserProcess> {
        Some(BrowserProcess {
            classification: BrowserClassification::of("Google Chrome", false, &[]),
            args: Vec::new(),
        })
    }

    async fn process_fingerprint(&self, pid: i64) -> Option<ProcessFingerprint> {
        Some(ProcessFingerprint {
            pid,
            start_time: Some(1),
            executable: None,
        })
    }

    async fn windows(&self, _: i64) -> Option<Vec<NativeWindow>> {
        double_escape(&preemption::armed().unwrap());
        Some(vec![NativeWindow {
            id: 7,
            title: "New Tab".to_owned(),
            bounds: Rect {
                x: 0.0,
                y: 0.0,
                width: 800.0,
                height: 600.0,
            },
        }])
    }

    async fn listening_ports(&self, _: i64) -> Vec<u16> {
        vec![self.port]
    }

    fn launch(&self, _: std::process::Command) -> std::io::Result<Box<dyn BrowserChild>> {
        self.launches.fetch_add(1, Ordering::SeqCst);
        Err(std::io::Error::other("launched after the stop"))
    }
}

#[tokio::test]
async fn a_stop_while_preparing_starts_no_browser_and_raises_no_prompt() {
    let _turn = TURN.lock().await;
    let profile = tempfile::tempdir().unwrap();
    let endpoint = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = endpoint.local_addr().unwrap().port();
    std::fs::write(
        profile.path().join("DevToolsActivePort"),
        format!("{port}\n/devtools/browser/test"),
    )
    .unwrap();
    let launches = Arc::new(AtomicUsize::new(0));
    let platform = Interrupted {
        profile: profile.path().to_owned(),
        port,
        launches: launches.clone(),
    };
    let mut registry = ToolRegistry::new();
    let engine = BrowserEngine::new_with_runtime_services(
        Arc::new(platform),
        registry.approval_broker(),
        registry.protected_resource_ownership(),
    );
    register_browser_tools(&engine, &mut registry);
    let registry = Arc::new(registry);
    registry.init_self_weak();

    for (session, mut args) in [
        (
            "launches",
            json!({"allow_launch": true, "profile": {"mode": "isolated_new"}}),
        ),
        (
            "attaches",
            json!({"pid": 42, "window_id": 7, "strategy": {"kind": "existing_profile"}}),
        ),
    ] {
        // Not stopped yet, so the call is admitted.
        arm();
        args["session"] = json!(session);
        let refused = registry
            .invoke_with_context("browser_prepare", args, unrestricted_context())
            .await;
        assert_eq!(
            code(&refused).as_deref(),
            Some("double_escape_abort"),
            "{session}: {refused:?}"
        );
    }
    assert_eq!(launches.load(Ordering::SeqCst), 0);
    let dialed = tokio::time::timeout(Duration::from_millis(50), endpoint.accept()).await;
    assert!(dialed.is_err(), "the browser was asked for its prompt");
    preemption::disarm();
}
