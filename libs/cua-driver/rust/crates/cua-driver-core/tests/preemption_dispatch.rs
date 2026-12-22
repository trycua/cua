// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Human preemption at the dispatch seam and inside `run_steps`.
//!
//! The controller is armed for the whole process, so this lives in its own
//! test binary and its tests take turns.

use cua_driver_core::authorization::PermissionMode;
use cua_driver_core::desktop_state::Dispatch;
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
    browser_clicks: Arc<AtomicUsize>,
    during_click: During,
    during_read: During,
    during_script: During,
}

fn harness() -> Harness {
    let mut registry = ToolRegistry::new();
    registry.register_session_tools();
    let clicks = Arc::new(AtomicUsize::new(0));
    let browser_clicks = Arc::new(AtomicUsize::new(0));
    let [during_click, during_read, during_script]: [During; 3] = Default::default();
    for (name, calls, during) in [
        ("click", clicks.clone(), &during_click),
        ("get_window_state", Arc::default(), &during_read),
        ("run_script", Arc::default(), &during_script),
        ("browser_click", browser_clicks.clone(), &During::default()),
        ("launch_app", Arc::default(), &During::default()),
        ("get_browser_state", Arc::default(), &During::default()),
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
        browser_clicks,
        during_click,
        during_read,
        during_script,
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
    assert!(preemption::admit_send().is_err());

    // Waiting does not lift it.
    quiet().await;
    let refused = call(&h, "click", window("stop")).await;
    assert_eq!(code(&refused).as_deref(), Some("double_escape_abort"));
    assert_eq!(h.clicks.load(Ordering::SeqCst), 1);

    // Told, then a fresh read: the session may act again.
    call(&h, "get_window_state", window("stop")).await;
    assert!(!controller.kill_switch_engaged());
    assert!(preemption::admit_send().is_ok());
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
    let (person, script) = (controller.clone(), h.clone());
    let codes = Arc::new(Mutex::new(Vec::new()));
    let seen = codes.clone();
    set(&h.during_script, async move {
        double_escape(&person);
        quiet().await;
        // The same session is cleared through another request.
        let session = script.clone();
        tokio::spawn(async move { told_then_read(&session, window("script")).await })
            .await
            .unwrap();
        let nested = script.registry.invoke("click", window("script")).await;
        seen.lock().unwrap().push(code(&nested));
    });
    call(&h, "run_script", json!({"session": "script"})).await;
    assert_eq!(
        *codes.lock().unwrap(),
        [Some("double_escape_abort".to_owned())]
    );
    assert_eq!(h.clicks.load(Ordering::SeqCst), 0);

    let sent = call(&h, "click", window("script")).await;
    assert_ne!(sent.is_error, Some(true), "{sent:?}");
    preemption::disarm();
}

#[tokio::test]
async fn a_stopped_request_cannot_clear_the_stop_with_its_own_read() {
    let _turn = TURN.lock().await;
    let controller = arm();
    let h = harness();
    let (person, script) = (controller.clone(), h.clone());
    set(&h.during_script, async move {
        double_escape(&person);
        quiet().await;
        for tool in ["click", "get_window_state"] {
            script.registry.invoke(tool, window("script")).await;
        }
    });
    call(&h, "run_script", json!({"session": "script"})).await;
    let refused = call(&h, "click", window("script")).await;
    assert_eq!(code(&refused).as_deref(), Some("double_escape_abort"));
    assert_eq!(h.clicks.load(Ordering::SeqCst), 0);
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
async fn sessions_that_are_one_caller_are_told_and_cleared_together() {
    let _turn = TURN.lock().await;
    let controller = arm();
    let h = harness();
    double_escape(&controller);
    quiet().await;
    let agent = || Dispatch::current().with_preemption_caller("agent".into());
    let refused = agent().scope(call(&h, "click", window("lookup"))).await;
    assert_eq!(code(&refused).as_deref(), Some("double_escape_abort"));
    let read = call(&h, "get_window_state", window("actor"));
    assert_ne!(agent().scope(read).await.is_error, Some(true));
    let sent = agent().scope(call(&h, "click", window("lookup"))).await;
    assert_ne!(sent.is_error, Some(true), "{sent:?}");

    // The same session outside the shared caller was told nothing.
    let refused = call(&h, "click", window("actor")).await;
    assert_eq!(code(&refused).as_deref(), Some("double_escape_abort"));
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
    for tool in ["end_session", "start_session"] {
        let result = call(&h, tool, json!({"session": "again"})).await;
        assert_ne!(result.is_error, Some(true), "{tool}: {result:?}");
    }
    let refused = call(&h, "click", window("again")).await;
    assert_eq!(code(&refused).as_deref(), Some("double_escape_abort"));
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

/// Browser input goes over DevTools, not through the native senders, so it
/// is held back at the socket. Releases still reach the page.
#[tokio::test]
async fn a_double_escape_stops_browser_input_but_not_its_releases() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let _turn = TURN.lock().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/devtools", listener.local_addr().unwrap());
    let received = Arc::new(Mutex::new(Vec::new()));
    let log = received.clone();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
        while let Some(Ok(Message::Text(text))) = socket.next().await {
            let call: Value = serde_json::from_str(&text).unwrap();
            log.lock().unwrap().push(
                call["params"]["type"]
                    .as_str()
                    .or(call["method"].as_str())
                    .unwrap()
                    .to_owned(),
            );
            let reply = json!({"id": call["id"], "result": {}}).to_string();
            socket.send(Message::Text(reply)).await.unwrap();
        }
    });
    let page = cua_driver_core::browser::cdp_ws::CdpConnection::connect(&url)
        .await
        .unwrap();
    let controller = arm();
    let send =
        |method: &'static str, kind: &'static str| page.call(None, method, json!({"type": kind}));

    send("Input.dispatchMouseEvent", "mousePressed")
        .await
        .unwrap();
    double_escape(&controller);
    for (method, kind) in [
        ("Input.dispatchMouseEvent", "mouseMoved"),
        ("Input.dispatchMouseEvent", "mousePressed"),
        ("Input.dispatchKeyEvent", "keyDown"),
        ("Input.insertText", "text"),
    ] {
        assert!(send(method, kind).await.is_err(), "{method} {kind}");
    }
    for (method, kind) in [
        ("Input.dispatchMouseEvent", "mouseReleased"),
        ("Input.dispatchKeyEvent", "keyUp"),
        ("Page.getLayoutMetrics", "read"),
    ] {
        send(method, kind).await.unwrap();
    }
    assert_eq!(
        *received.lock().unwrap(),
        ["mousePressed", "mouseReleased", "keyUp", "read"]
    );
    preemption::disarm();
}

/// Browser tools and launches send no native input, so nothing but the stop
/// holds them back, and a page read is enough to lift it for their caller.
#[tokio::test]
async fn a_double_escape_also_stops_browser_actions_and_launches() {
    let _turn = TURN.lock().await;
    let controller = arm();
    let h = harness();

    controller.record_physical_event(human(PhysicalEventKind::PointerMove));
    call(&h, "browser_click", window("page")).await;
    assert_eq!(h.browser_clicks.load(Ordering::SeqCst), 1);

    double_escape(&controller);
    quiet().await;
    told_then_read(&h, window("other")).await;
    assert!(!controller.kill_switch_engaged());
    for tool in ["browser_click", "launch_app"] {
        let refused = call(&h, tool, window("page")).await;
        assert_eq!(
            code(&refused).as_deref(),
            Some("double_escape_abort"),
            "{tool}"
        );
    }
    assert_eq!(h.browser_clicks.load(Ordering::SeqCst), 1);

    call(&h, "get_browser_state", window("page")).await;
    call(&h, "browser_click", window("page")).await;
    assert_eq!(h.browser_clicks.load(Ordering::SeqCst), 2);
    // The page says nothing about the window's pixels.
    let blind = call(&h, "click", pixel("page")).await;
    assert_eq!(
        code(&blind).as_deref(),
        Some("reobserve_required_after_interruption")
    );
    preemption::disarm();
}
