// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Listening for the person's input, for
//! [`cua_driver_core::preemption`].
//!
//! A listen-only `CGEventTap` (`kCGEventTapOptionListenOnly`) on its own
//! thread reports each physical event to the controller. It cannot change,
//! delay or drop an event; it only watches. The driver's own events are
//! skipped: they carry the tag from [`super::source`], and an event whose
//! source is this process is skipped as well.
//!
//! It is off unless the operator sets [`ARM_ENV`], and then it starts only
//! when the process already has Input Monitoring. That is read with
//! `CGPreflightListenEventAccess`, which never shows a permission dialog; the
//! tap is not created without it, because creating one is what prompts. With
//! the switch unset, the permission missing, or no window server, nothing is
//! armed and the driver behaves as it did before.

use std::ffi::c_void;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::time::Duration;

use core_foundation::runloop::kCFRunLoopCommonModes;
use cua_driver_core::preemption::{
    monotonic_now_ms, PhysicalEventKind, PhysicalInputEvent, PreemptionConfig,
    PreemptionController, AGENT_EVENT_SOURCE_USER_DATA,
};

/// Set to `1` to yield to the person's input and honor the double-Escape kill
/// switch. Needs Input Monitoring; without it this does nothing.
pub const ARM_ENV: &str = "CUA_DRIVER_HUMAN_PREEMPTION";

// <CoreGraphics/CGEventTypes.h>
const HID_EVENT_TAP: u32 = 0;
const SESSION_EVENT_TAP: u32 = 1;
const HEAD_INSERT_EVENT_TAP: u32 = 0;
const EVENT_TAP_OPTION_LISTEN_ONLY: u32 = 1;

const LEFT_MOUSE_DOWN: u32 = 1;
const LEFT_MOUSE_UP: u32 = 2;
const RIGHT_MOUSE_DOWN: u32 = 3;
const RIGHT_MOUSE_UP: u32 = 4;
const MOUSE_MOVED: u32 = 5;
const LEFT_MOUSE_DRAGGED: u32 = 6;
const RIGHT_MOUSE_DRAGGED: u32 = 7;
const KEY_DOWN: u32 = 10;
const KEY_UP: u32 = 11;
const FLAGS_CHANGED: u32 = 12;
const SCROLL_WHEEL: u32 = 22;
const OTHER_MOUSE_DOWN: u32 = 25;
const OTHER_MOUSE_UP: u32 = 26;
const OTHER_MOUSE_DRAGGED: u32 = 27;
const TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
const TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;

const KEYBOARD_EVENT_AUTOREPEAT: u32 = 8;
const KEYBOARD_EVENT_KEYCODE: u32 = 9;
const EVENT_SOURCE_UNIX_PROCESS_ID: u32 = 41;
const EVENT_SOURCE_USER_DATA: u32 = 42;

const WATCHED_EVENTS: [u32; 14] = [
    LEFT_MOUSE_DOWN,
    LEFT_MOUSE_UP,
    RIGHT_MOUSE_DOWN,
    RIGHT_MOUSE_UP,
    MOUSE_MOVED,
    LEFT_MOUSE_DRAGGED,
    RIGHT_MOUSE_DRAGGED,
    KEY_DOWN,
    KEY_UP,
    FLAGS_CHANGED,
    SCROLL_WHEEL,
    OTHER_MOUSE_DOWN,
    OTHER_MOUSE_UP,
    OTHER_MOUSE_DRAGGED,
];

fn event_mask() -> u64 {
    WATCHED_EVENTS
        .iter()
        .fold(0, |mask, event_type| mask | (1u64 << event_type))
}

type EventRef = *mut c_void;
type MachPortRef = *mut c_void;
type TapCallback = extern "C" fn(
    proxy: *mut c_void,
    event_type: u32,
    event: EventRef,
    user_info: *mut c_void,
) -> EventRef;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGPreflightListenEventAccess() -> bool;
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: TapCallback,
        user_info: *mut c_void,
    ) -> MachPortRef;
    fn CGEventTapEnable(tap: MachPortRef, enable: bool);
    fn CGEventGetIntegerValueField(event: EventRef, field: u32) -> i64;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFMachPortCreateRunLoopSource(
        allocator: *const c_void,
        port: MachPortRef,
        order: isize,
    ) -> *mut c_void;
    fn CFRunLoopGetCurrent() -> *mut c_void;
    fn CFRunLoopAddSource(run_loop: *mut c_void, source: *mut c_void, mode: *const c_void);
    fn CFRunLoopRun();
    fn CFMachPortInvalidate(port: MachPortRef);
    fn CFRelease(cf: *const c_void);
}

/// Whether this process may listen to input events. Never prompts.
pub fn has_listen_event_access() -> bool {
    unsafe { CGPreflightListenEventAccess() }
}

/// The fields of one tapped event that decide what it means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TappedEvent {
    pub event_type: u32,
    pub keycode: i64,
    pub autorepeat: i64,
    pub source_user_data: i64,
    pub source_pid: i64,
}

/// What the person did, or `None` for the driver's own event and for an event
/// type that is not input. `own_pid` is this process.
pub fn classify(event: TappedEvent, own_pid: i64, timestamp_ms: u64) -> Option<PhysicalInputEvent> {
    if event.source_user_data == AGENT_EVENT_SOURCE_USER_DATA {
        // The driver's own event: tagged by `input::source` when it posts.
        return None;
    }
    // Hardware events carry no source process. One that names this process
    // was posted by the driver on a path that did not tag it.
    if event.source_pid != 0 && event.source_pid == own_pid {
        return None;
    }
    let kind = match event.event_type {
        MOUSE_MOVED | LEFT_MOUSE_DRAGGED | RIGHT_MOUSE_DRAGGED | OTHER_MOUSE_DRAGGED => {
            PhysicalEventKind::PointerMove
        }
        LEFT_MOUSE_DOWN | LEFT_MOUSE_UP | RIGHT_MOUSE_DOWN | RIGHT_MOUSE_UP | OTHER_MOUSE_DOWN
        | OTHER_MOUSE_UP | SCROLL_WHEEL => PhysicalEventKind::ClickOrScroll,
        KEY_DOWN => PhysicalEventKind::KeyDown {
            keycode: u16::try_from(event.keycode).unwrap_or(u16::MAX),
            is_autorepeat: event.autorepeat != 0,
        },
        KEY_UP | FLAGS_CHANGED => PhysicalEventKind::KeyOther,
        _ => return None,
    };
    Some(PhysicalInputEvent {
        kind,
        source_user_data: event.source_user_data,
        timestamp_ms,
    })
}

/// Why the listener is not running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotArmed {
    /// [`ARM_ENV`] is not set. The default.
    NotRequested,
    /// Unit tests never listen to the desktop they run on.
    UnderTest,
    NoWindowServer,
    InputMonitoringNotGranted,
    TapNotCreated,
}

impl NotArmed {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotRequested => "not_requested",
            Self::UnderTest => "under_test",
            Self::NoWindowServer => "no_window_server",
            Self::InputMonitoringNotGranted => "input_monitoring_not_granted",
            Self::TapNotCreated => "event_tap_not_created",
        }
    }
}

fn requested(value: Option<&str>) -> bool {
    matches!(
        value
            .map(|value| value.trim().to_ascii_lowercase())
            .as_deref(),
        Some("1" | "true" | "on" | "yes")
    )
}

/// Whether the tap may be created. The permission is asked for last and only
/// when everything else allows it, and it is asked without a dialog.
fn may_listen(
    requested: bool,
    under_test: bool,
    window_server: impl FnOnce() -> bool,
    listen_access: impl FnOnce() -> bool,
) -> Result<(), NotArmed> {
    if !requested {
        return Err(NotArmed::NotRequested);
    }
    if under_test {
        return Err(NotArmed::UnderTest);
    }
    if !window_server() {
        return Err(NotArmed::NoWindowServer);
    }
    if !listen_access() {
        return Err(NotArmed::InputMonitoringNotGranted);
    }
    Ok(())
}

struct TapContext {
    controller: Arc<PreemptionController>,
    port: AtomicPtr<c_void>,
    own_pid: i64,
}

extern "C" fn on_event(
    _proxy: *mut c_void,
    event_type: u32,
    event: EventRef,
    user_info: *mut c_void,
) -> EventRef {
    if user_info.is_null() {
        return event;
    }
    // A panic must not unwind into CoreGraphics.
    let _ = std::panic::catch_unwind(|| {
        // SAFETY: `user_info` is the context `listen` keeps for as long as the
        // tap can call back.
        let context = unsafe { &*(user_info as *const TapContext) };
        if matches!(
            event_type,
            TAP_DISABLED_BY_TIMEOUT | TAP_DISABLED_BY_USER_INPUT
        ) {
            // The system switches a tap off when its callback was slow or
            // input was secured for a moment. Switch it back on.
            let port = context.port.load(Ordering::Acquire);
            if !port.is_null() {
                unsafe { CGEventTapEnable(port, true) };
            }
            return;
        }
        if event.is_null() {
            return;
        }
        let field = |field: u32| unsafe { CGEventGetIntegerValueField(event, field) };
        let is_key_down = event_type == KEY_DOWN;
        let tapped = TappedEvent {
            event_type,
            keycode: if is_key_down {
                field(KEYBOARD_EVENT_KEYCODE)
            } else {
                0
            },
            autorepeat: if is_key_down {
                field(KEYBOARD_EVENT_AUTOREPEAT)
            } else {
                0
            },
            source_user_data: field(EVENT_SOURCE_USER_DATA),
            source_pid: field(EVENT_SOURCE_UNIX_PROCESS_ID),
        };
        if let Some(physical) = classify(tapped, context.own_pid, monotonic_now_ms()) {
            context.controller.record_physical_event(physical);
        }
    });
    // Listen-only: the event goes on untouched.
    event
}

/// How long [`start`] waits for the tap before it gives up on it.
const TAP_READY_TIMEOUT: Duration = Duration::from_secs(2);

/// Tell [`start`] the tap is up, then `serve` it. The channel holds nothing, so
/// the send succeeds only when `start` takes it: once `start` has given up,
/// nobody arms the controller, and the tap must `shut_down` instead.
fn serve_if_awaited(
    ready: &mpsc::SyncSender<Option<&'static str>>,
    location: &'static str,
    serve: impl FnOnce(),
    shut_down: impl FnOnce(),
) {
    if ready.send(Some(location)).is_ok() {
        serve();
    } else {
        shut_down();
    }
}

/// Create the tap on this thread and serve it for the life of the process.
fn listen(controller: Arc<PreemptionController>, ready: mpsc::SyncSender<Option<&'static str>>) {
    let context = Box::into_raw(Box::new(TapContext {
        controller,
        port: AtomicPtr::new(std::ptr::null_mut()),
        own_pid: i64::from(std::process::id()),
    }));
    let create = |location: u32| unsafe {
        CGEventTapCreate(
            location,
            HEAD_INSERT_EVENT_TAP,
            EVENT_TAP_OPTION_LISTEN_ONLY,
            event_mask(),
            on_event,
            context.cast(),
        )
    };
    // The HID tap sees input before any session filter; the session tap is
    // what remains where the HID one is not available.
    let (port, location) = match create(HID_EVENT_TAP) {
        port if !port.is_null() => (port, "hid"),
        _ => (create(SESSION_EVENT_TAP), "session"),
    };
    if port.is_null() {
        // SAFETY: no tap holds the context.
        drop(unsafe { Box::from_raw(context) });
        let _ = ready.send(None);
        return;
    }
    // Events reach the callback only from this thread's run loop.
    let shut_down = || unsafe {
        CFMachPortInvalidate(port);
        CFRelease(port as *const c_void);
        // SAFETY: the tap is gone, so nothing holds the context.
        drop(Box::from_raw(context));
    };
    // SAFETY: `context` is live until the tap is shut down.
    unsafe { (*context).port.store(port, Ordering::Release) };
    let source = unsafe { CFMachPortCreateRunLoopSource(std::ptr::null(), port, 0) };
    if source.is_null() {
        shut_down();
        let _ = ready.send(None);
        return;
    }
    unsafe {
        CFRunLoopAddSource(CFRunLoopGetCurrent(), source, kCFRunLoopCommonModes.cast());
        CGEventTapEnable(port, true);
    }
    serve_if_awaited(
        &ready,
        location,
        || unsafe { CFRunLoopRun() },
        || {
            unsafe { CFRelease(source as *const c_void) };
            shut_down();
        },
    );
}

fn start() -> Result<&'static str, NotArmed> {
    may_listen(
        requested(std::env::var(ARM_ENV).ok().as_deref()),
        cfg!(test),
        crate::session::has_graphic_access,
        has_listen_event_access,
    )?;
    let controller = Arc::new(PreemptionController::new(
        PreemptionConfig::default(),
        Some(Arc::new(|| {
            let released = super::held_inputs::release_all_held_inputs();
            tracing::warn!(
                buttons = released.buttons.len(),
                modifiers = released.modifiers.len(),
                "double Escape: stopped the agent's input and released what it held"
            );
        })),
    ));
    let (ready, started) = mpsc::sync_channel(0);
    let for_tap = controller.clone();
    std::thread::Builder::new()
        .name("cua-human-preemption".to_owned())
        .spawn(move || listen(for_tap, ready))
        .map_err(|_| NotArmed::TapNotCreated)?;
    let location = started
        .recv_timeout(TAP_READY_TIMEOUT)
        .ok()
        .flatten()
        .ok_or(NotArmed::TapNotCreated)?;
    // Tag first: no untagged event of ours may reach an armed controller.
    super::source::enable_tagging();
    cua_driver_core::preemption::arm(controller);
    Ok(location)
}

/// Start listening if the operator asked for it and the process is allowed to.
/// Once per process; later calls return the first answer. Never prompts.
pub fn arm_if_requested() -> Result<&'static str, NotArmed> {
    static STARTED: OnceLock<Result<&'static str, NotArmed>> = OnceLock::new();
    *STARTED.get_or_init(|| {
        let outcome = start();
        match outcome {
            Ok(location) => tracing::info!(location, "human preemption armed"),
            Err(NotArmed::NotRequested | NotArmed::UnderTest) => {}
            Err(reason) => tracing::warn!(
                reason = reason.as_str(),
                "{ARM_ENV} is set but human preemption is not armed"
            ),
        }
        outcome
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::preemption::{InputOutcome, InterruptionKind, MACOS_KEYCODE_ESCAPE};
    use std::cell::Cell;

    const OWN_PID: i64 = 4242;

    fn tapped(event_type: u32) -> TappedEvent {
        TappedEvent {
            event_type,
            keycode: 0,
            autorepeat: 0,
            source_user_data: 0,
            source_pid: 0,
        }
    }

    fn kind(event_type: u32) -> Option<PhysicalEventKind> {
        classify(tapped(event_type), OWN_PID, 1).map(|event| event.kind)
    }

    #[test]
    fn every_watched_event_type_is_classified() {
        for event_type in [
            MOUSE_MOVED,
            LEFT_MOUSE_DRAGGED,
            RIGHT_MOUSE_DRAGGED,
            OTHER_MOUSE_DRAGGED,
        ] {
            assert_eq!(kind(event_type), Some(PhysicalEventKind::PointerMove));
        }
        for event_type in [
            LEFT_MOUSE_DOWN,
            LEFT_MOUSE_UP,
            RIGHT_MOUSE_DOWN,
            RIGHT_MOUSE_UP,
            OTHER_MOUSE_DOWN,
            OTHER_MOUSE_UP,
            SCROLL_WHEEL,
        ] {
            assert_eq!(kind(event_type), Some(PhysicalEventKind::ClickOrScroll));
        }
        for event_type in [KEY_UP, FLAGS_CHANGED] {
            assert_eq!(kind(event_type), Some(PhysicalEventKind::KeyOther));
        }
        for event_type in WATCHED_EVENTS {
            assert!(kind(event_type).is_some(), "event type {event_type}");
            assert_ne!(event_mask() & (1 << event_type), 0);
        }
        assert_eq!(event_mask().count_ones() as usize, WATCHED_EVENTS.len());
        // Not input, and the tap's own notices.
        for event_type in [
            0,
            13,
            14,
            TAP_DISABLED_BY_TIMEOUT,
            TAP_DISABLED_BY_USER_INPUT,
        ] {
            assert_eq!(kind(event_type), None);
        }
    }

    #[test]
    fn a_key_down_keeps_its_keycode_and_whether_it_repeats() {
        let event = classify(
            TappedEvent {
                keycode: i64::from(MACOS_KEYCODE_ESCAPE),
                autorepeat: 1,
                ..tapped(KEY_DOWN)
            },
            OWN_PID,
            77,
        )
        .unwrap();
        assert_eq!(
            event.kind,
            PhysicalEventKind::KeyDown {
                keycode: MACOS_KEYCODE_ESCAPE,
                is_autorepeat: true,
            }
        );
        assert_eq!(event.timestamp_ms, 77);
    }

    #[test]
    fn the_drivers_own_events_are_dropped_by_tag_and_by_source_process() {
        for event_type in WATCHED_EVENTS {
            let tagged = TappedEvent {
                source_user_data: AGENT_EVENT_SOURCE_USER_DATA,
                ..tapped(event_type)
            };
            assert_eq!(classify(tagged, OWN_PID, 1), None);
            let ours = TappedEvent {
                source_pid: OWN_PID,
                ..tapped(event_type)
            };
            assert_eq!(classify(ours, OWN_PID, 1), None);
        }
        // Another program's synthetic input is not ours to ignore, and neither
        // is an event with some other tag.
        let other_process = TappedEvent {
            source_pid: OWN_PID + 1,
            ..tapped(KEY_DOWN)
        };
        assert!(classify(other_process, OWN_PID, 1).is_some());
        let other_tag = TappedEvent {
            source_user_data: 7,
            ..tapped(KEY_DOWN)
        };
        assert!(classify(other_tag, OWN_PID, 1).is_some());
    }

    #[test]
    fn tapped_escapes_drive_the_kill_switch_and_tagged_ones_do_not() {
        let controller = PreemptionController::default();
        let escape = |source_user_data: i64| TappedEvent {
            keycode: i64::from(MACOS_KEYCODE_ESCAPE),
            source_user_data,
            ..tapped(KEY_DOWN)
        };
        // The driver pressing Escape twice (a `press_key` step) is not a stop.
        for at in [1_000, 1_100] {
            assert_eq!(
                classify(escape(AGENT_EVENT_SOURCE_USER_DATA), OWN_PID, at),
                None
            );
        }
        assert!(!controller.kill_switch_engaged());

        for at in [2_000, 2_100] {
            let event = classify(escape(0), OWN_PID, at).unwrap();
            controller.record_physical_event(event);
        }
        assert!(controller.kill_switch_engaged());
        assert_eq!(
            controller.snapshot_at(2_100).last_interruption_kind,
            Some(InterruptionKind::DoubleEscape)
        );
        // And a tagged event fed straight to the controller is still ignored.
        assert_eq!(
            controller.record_physical_event(PhysicalInputEvent {
                kind: PhysicalEventKind::PointerMove,
                source_user_data: AGENT_EVENT_SOURCE_USER_DATA,
                timestamp_ms: 3_000,
            }),
            InputOutcome::IgnoredAgentEvent
        );
    }

    #[test]
    fn only_an_explicit_switch_asks_for_it() {
        for on in ["1", "true", " ON ", "yes"] {
            assert!(requested(Some(on)), "{on}");
        }
        for off in [None, Some(""), Some("0"), Some("false"), Some("2")] {
            assert!(!requested(off), "{off:?}");
        }
    }

    #[test]
    fn the_permission_is_read_last_and_only_when_asked_for() {
        let asked = Cell::new(false);
        let listen = || {
            asked.set(true);
            true
        };
        assert_eq!(
            may_listen(false, false, || true, listen),
            Err(NotArmed::NotRequested)
        );
        assert_eq!(
            may_listen(true, true, || true, listen),
            Err(NotArmed::UnderTest)
        );
        assert_eq!(
            may_listen(true, false, || false, listen),
            Err(NotArmed::NoWindowServer)
        );
        assert!(!asked.get(), "nothing above may touch the permission");
        assert_eq!(
            may_listen(true, false, || true, || false),
            Err(NotArmed::InputMonitoringNotGranted)
        );
        assert_eq!(may_listen(true, false, || true, listen), Ok(()));
        assert!(asked.get());
    }

    #[test]
    fn a_tap_nobody_waits_for_any_more_shuts_down() {
        for awaited in [true, false] {
            let (ready, started) = mpsc::sync_channel(0);
            let (served, shut) = (Cell::new(false), Cell::new(false));
            std::thread::scope(|threads| {
                if awaited {
                    threads.spawn(move || {
                        assert_eq!(started.recv_timeout(TAP_READY_TIMEOUT), Ok(Some("hid")));
                    });
                } else {
                    assert!(started.recv_timeout(Duration::from_millis(1)).is_err());
                    drop(started);
                }
                serve_if_awaited(&ready, "hid", || served.set(true), || shut.set(true));
            });
            assert_eq!((served.get(), shut.get()), (awaited, !awaited));
        }
    }

    #[test]
    fn a_unit_test_never_arms_the_listener() {
        assert!(matches!(
            arm_if_requested(),
            Err(NotArmed::NotRequested | NotArmed::UnderTest)
        ));
        assert!(cua_driver_core::preemption::armed().is_none());
    }
}
