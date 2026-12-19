// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Low-latency, stateful input delivery to one macOS window or display.
//!
//! A window session posts to the window's process (background) or through
//! the HID stream after activating it (persistent foreground). A display
//! session (`region`) has no window to address background input to, so it
//! only accepts persistent-foreground delivery and posts through the HID
//! stream at the region's global coordinates, exactly like physical input:
//! what a whole-desktop viewer needs to click the Dock, the menu bar or any
//! window.
//!
//! Automation tools intentionally trade latency for verification, focus
//! containment, and human-readable results. Interactive remoting has a
//! different contract: preserve the source device's event ordering and
//! semantics while doing as little work as possible between receipt and
//! native dispatch. This module provides that lower-level contract without
//! changing the existing one-shot tools.
//!
//! The one thing the session adds to a viewer's events is the click count.
//! The wire carries none, and macOS does not count a posted event's presses
//! the way it counts a physical mouse's, so the session counts them itself
//! and stamps `kCGMouseEventClickState` on each press and release.

use std::{
    sync::{
        mpsc::{self, Receiver, SyncSender, TrySendError},
        Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use core_graphics::{
    event::{
        CGEvent, CGEventFlags, CGEventTapLocation, CGEventType, CGMouseButton, EventField,
        ScrollEventUnit,
    },
    event_source::{CGEventSource, CGEventSourceStateID},
    geometry::CGPoint,
};
use foreign_types::ForeignType;

const TEXT_EVENT_UTF16_UNITS: usize = 20;
const SCROLL_PHASE_FIELD: u32 = 99;
const SCROLL_MOMENTUM_PHASE_FIELD: u32 = 123;

// The event, batch, receipt and error types are the cross-platform contract
// in `cua_driver_core::interactive_input`; this module is the macOS native
// session behind it.
use cua_driver_core::interactive_input::{extract_integral, gestures::CLICK_SLOP_PX, ClickCounter};
pub use cua_driver_core::interactive_input::{
    GesturePhase, InteractiveDeliveryMode, InteractiveInputBatch, InteractiveInputError,
    InteractiveInputEvent, InteractiveInputReceipt, KeyState, Modifier, PointerButton,
    PointerPhase,
};

#[derive(Debug, Clone)]
pub struct InteractiveInputConfig {
    /// Target window's process (0 for a display region).
    pub pid: i32,
    /// Target window (0 for a display region).
    pub window_id: u32,
    /// A display region in global logical points `(x, y, width, height)`,
    /// used instead of a window when set. Needs
    /// [`InteractiveDeliveryMode::PersistentForeground`].
    pub region: Option<(f64, f64, f64, f64)>,
    pub delivery_mode: InteractiveDeliveryMode,
    /// Number of batches waiting for the native worker. A full queue returns
    /// backpressure to the caller instead of silently dropping input.
    pub queue_capacity: usize,
}

impl InteractiveInputConfig {
    pub fn persistent_foreground(pid: i32, window_id: u32) -> Self {
        Self {
            pid,
            window_id,
            region: None,
            delivery_mode: InteractiveDeliveryMode::PersistentForeground,
            queue_capacity: 32,
        }
    }

    /// A display region (global logical points) with HID delivery.
    pub fn display(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            pid: 0,
            window_id: 0,
            region: Some((x, y, width, height)),
            delivery_mode: InteractiveDeliveryMode::PersistentForeground,
            queue_capacity: 32,
        }
    }
}

type Result<T> = std::result::Result<T, InteractiveInputError>;

struct WorkItem {
    batch: InteractiveInputBatch,
    reply: mpsc::Sender<Result<InteractiveInputReceipt>>,
}

/// A persistent, thread-safe handle to one native input worker.
///
/// The worker owns and reuses one `CGEventSource`, pointer-button state, click
/// grouping, and fractional scroll residuals. Native CoreGraphics objects
/// never cross threads.
pub struct InteractiveInputSession {
    sender: Option<SyncSender<WorkItem>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl InteractiveInputSession {
    pub fn open(config: InteractiveInputConfig) -> Result<Self> {
        validate_config(&config)?;
        let capacity = config.queue_capacity.max(1);
        let (sender, receiver) = mpsc::sync_channel(capacity);
        let (ready_tx, ready_rx) = mpsc::channel();
        let worker = thread::Builder::new()
            .name(format!("cua-input-{}-{}", config.pid, config.window_id))
            .spawn(move || run_worker(config, receiver, ready_tx))
            .map_err(|e| InteractiveInputError::Native(e.to_string()))?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                sender: Some(sender),
                worker: Mutex::new(Some(worker)),
            }),
            Ok(Err(error)) => {
                let _ = worker.join();
                Err(error)
            }
            Err(_) => {
                let _ = worker.join();
                Err(InteractiveInputError::Closed)
            }
        }
    }

    /// Deliver one ordered batch and wait only until CoreGraphics has accepted
    /// every event. This is a native-dispatch acknowledgement, not application
    /// state verification.
    pub fn dispatch(&self, batch: InteractiveInputBatch) -> Result<InteractiveInputReceipt> {
        validate_batch(&batch)?;
        let (reply, receipt) = mpsc::channel();
        let item = WorkItem { batch, reply };
        let sender = self.sender.as_ref().ok_or(InteractiveInputError::Closed)?;
        match sender.try_send(item) {
            Ok(()) => receipt.recv().map_err(|_| InteractiveInputError::Closed)?,
            Err(TrySendError::Full(_)) => Err(InteractiveInputError::Backpressure),
            Err(TrySendError::Disconnected(_)) => Err(InteractiveInputError::Closed),
        }
    }
}

impl Drop for InteractiveInputSession {
    fn drop(&mut self) {
        // Disconnecting the final sender lets the worker drain accepted input
        // before exiting. No accepted key-up or pointer-up is discarded.
        self.sender.take();
        if let Ok(mut worker) = self.worker.lock() {
            if let Some(worker) = worker.take() {
                let _ = worker.join();
            }
        }
    }
}

fn validate_config(config: &InteractiveInputConfig) -> Result<()> {
    if let Some((x, y, width, height)) = config.region {
        if ![x, y, width, height].iter().all(|v| v.is_finite()) || width <= 0.0 || height <= 0.0 {
            return Err(InteractiveInputError::InvalidTarget(
                "display region must be finite with a positive size".to_owned(),
            ));
        }
        if config.delivery_mode == InteractiveDeliveryMode::Background {
            return Err(InteractiveInputError::WouldRequireActivation(
                "a display region has no window to address background input to".to_owned(),
            ));
        }
        return Ok(());
    }
    if config.pid <= 0 {
        return Err(InteractiveInputError::InvalidTarget(
            "pid must be positive".to_owned(),
        ));
    }
    if config.window_id == 0 {
        return Err(InteractiveInputError::InvalidTarget(
            "window_id must be non-zero".to_owned(),
        ));
    }
    target_window_bounds(config)?;
    Ok(())
}

fn target_window_bounds(config: &InteractiveInputConfig) -> Result<crate::windows::WindowBounds> {
    if let Some((x, y, width, height)) = config.region {
        return Ok(crate::windows::WindowBounds {
            x,
            y,
            width,
            height,
        });
    }
    crate::windows::all_windows()
        .into_iter()
        .find(|window| window.window_id == config.window_id && window.pid == config.pid)
        .map(|window| window.bounds)
        .ok_or_else(|| {
            InteractiveInputError::InvalidTarget(format!(
                "window {} is not owned by pid {}",
                config.window_id, config.pid
            ))
        })
}

fn validate_batch(batch: &InteractiveInputBatch) -> Result<()> {
    cua_driver_core::interactive_input::validate_batch(batch).map(|_| ())
}

fn run_worker(
    config: InteractiveInputConfig,
    receiver: Receiver<WorkItem>,
    ready: mpsc::Sender<Result<()>>,
) {
    let source = match CGEventSource::new(CGEventSourceStateID::HIDSystemState) {
        Ok(source) => source,
        Err(_) => {
            let _ = ready.send(Err(InteractiveInputError::Native(
                "CGEventSource::new failed".to_owned(),
            )));
            return;
        }
    };
    let bounds = match target_window_bounds(&config) {
        Ok(bounds) => bounds,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    let mut state = NativeInputState::new(config, source, bounds);
    if let Err(error) = state.prepare_target() {
        let _ = ready.send(Err(error));
        return;
    }
    if ready.send(Ok(())).is_err() {
        return;
    }

    for item in receiver {
        let started = Instant::now();
        let result = state
            .dispatch_batch(&item.batch)
            .map(|()| InteractiveInputReceipt {
                through_sequence: item.batch.first_sequence + item.batch.events.len() as u64 - 1,
                event_count: item.batch.events.len(),
                dispatch_micros: started.elapsed().as_micros().min(u64::MAX as u128) as u64,
            });
        let _ = item.reply.send(result);
    }
}

/// One pointer sample ready to post: the native event, the point in the
/// target's own coordinates, the button it concerns, the click count stamped
/// on it (`None` for a move or drag), and its click group.
struct PointerSample {
    event: CGEvent,
    window_local: (f64, f64),
    button: PointerButton,
    click_state: Option<i64>,
    click_group: i64,
}

/// A button held down: the click count and group its release carries.
#[derive(Debug, Clone, Copy)]
struct HeldPress {
    button: PointerButton,
    click_state: i64,
    click_group: i64,
}

struct NativeInputState {
    config: InteractiveInputConfig,
    source: CGEventSource,
    pressed_button: Option<PointerButton>,
    click_group_id: i64,
    clicks: ClickCounter,
    /// Buttons down now, oldest first, each with its own count and group.
    held: Vec<HeldPress>,
    scroll_residual_x: f64,
    scroll_residual_y: f64,
    bounds: crate::windows::WindowBounds,
    last_bounds_refresh: Instant,
}

impl NativeInputState {
    fn new(
        config: InteractiveInputConfig,
        source: CGEventSource,
        bounds: crate::windows::WindowBounds,
    ) -> Self {
        Self {
            config,
            source,
            pressed_button: None,
            click_group_id: 1,
            clicks: ClickCounter::new(double_click_interval(), CLICK_SLOP_PX),
            held: Vec::new(),
            scroll_residual_x: 0.0,
            scroll_residual_y: 0.0,
            bounds,
            last_bounds_refresh: Instant::now(),
        }
    }

    fn prepare_target(&self) -> Result<()> {
        // A display has no process to bring forward: input goes wherever
        // the pointer lands, like a physical mouse.
        if self.config.region.is_some() {
            return Ok(());
        }
        if self.config.delivery_mode == InteractiveDeliveryMode::PersistentForeground
            && crate::apps::frontmost_pid() != Some(self.config.pid)
        {
            if !crate::input::skylight::set_front_process_persistently(
                self.config.pid as libc::pid_t,
                self.config.window_id,
            ) {
                crate::apps::activate_pid(self.config.pid);
            }
            // Paid once when opening the session, never on the event hot path.
            thread::sleep(std::time::Duration::from_millis(40));
        }
        Ok(())
    }

    fn dispatch_batch(&mut self, batch: &InteractiveInputBatch) -> Result<()> {
        if self.config.region.is_none()
            && self.config.delivery_mode == InteractiveDeliveryMode::PersistentForeground
            && crate::apps::frontmost_pid() != Some(self.config.pid)
        {
            self.prepare_target()?;
        }
        self.refresh_bounds_if_due()?;
        for event in &batch.events {
            self.dispatch_event(event)?;
        }
        Ok(())
    }

    fn dispatch_event(&mut self, event: &InteractiveInputEvent) -> Result<()> {
        match event {
            InteractiveInputEvent::TextCommit { text } => self.commit_text(text),
            InteractiveInputEvent::Key {
                key,
                state,
                modifiers,
                repeat,
            } => self.key(key, *state, modifiers, *repeat),
            InteractiveInputEvent::Pointer {
                phase,
                button,
                x_normalized,
                y_normalized,
                modifiers,
            } => self.pointer(*phase, *button, *x_normalized, *y_normalized, modifiers),
            InteractiveInputEvent::Scroll {
                x_normalized,
                y_normalized,
                delta_x,
                delta_y,
                phase,
                momentum_phase,
                precise,
            } => self.scroll(
                *x_normalized,
                *y_normalized,
                *delta_x,
                *delta_y,
                *phase,
                *momentum_phase,
                *precise,
            ),
        }
    }

    fn commit_text(&self, text: &str) -> Result<()> {
        for chunk in text_event_chunks(text) {
            let down = CGEvent::new_keyboard_event(self.source.clone(), 0, true)
                .map_err(|_| native("keyboard down creation failed"))?;
            down.set_string_from_utf16_unchecked(&chunk);
            down.set_flags(CGEventFlags::CGEventFlagNull);
            self.post_keyboard(&down);

            let up = CGEvent::new_keyboard_event(self.source.clone(), 0, false)
                .map_err(|_| native("keyboard up creation failed"))?;
            up.set_string_from_utf16_unchecked(&chunk);
            up.set_flags(CGEventFlags::CGEventFlagNull);
            self.post_keyboard(&up);
        }
        Ok(())
    }

    fn key(&self, key: &str, state: KeyState, modifiers: &[Modifier], repeat: bool) -> Result<()> {
        let key_code = interactive_key_code(key)
            .map_err(|error| InteractiveInputError::InvalidBatch(error.to_string()))?;
        let event =
            CGEvent::new_keyboard_event(self.source.clone(), key_code, state == KeyState::Down)
                .map_err(|_| native("keyboard event creation failed"))?;
        event.set_flags(modifier_flags(modifiers));
        event.set_integer_value_field(EventField::KEYBOARD_EVENT_AUTOREPEAT, i64::from(repeat));
        self.post_keyboard(&event);
        Ok(())
    }

    fn pointer(
        &mut self,
        phase: PointerPhase,
        button: Option<PointerButton>,
        x_normalized: f64,
        y_normalized: f64,
        modifiers: &[Modifier],
    ) -> Result<()> {
        let sample = self.pointer_event(phase, button, x_normalized, y_normalized, modifiers)?;
        self.post_pointer(
            &sample.event,
            sample.window_local,
            sample.button,
            sample.click_state,
            sample.click_group,
        );
        Ok(())
    }

    /// The native event for one pointer sample, with the click count a
    /// physical mouse would carry: a press, and its release, read
    /// `kCGMouseEventClickState` 1, 2, 3… when presses of one button follow
    /// each other within the user's double-click interval at one spot. macOS
    /// leaves a posted event's count as created (1 on a down, 0 on an up), so
    /// without the stamp every press reaches the app as a lone click and a
    /// viewer's double-click never selects a word or opens an icon.
    fn pointer_event(
        &mut self,
        phase: PointerPhase,
        button: Option<PointerButton>,
        x_normalized: f64,
        y_normalized: f64,
        modifiers: &[Modifier],
    ) -> Result<PointerSample> {
        let (point, window_local) = self.resolve_point(x_normalized, y_normalized)?;
        let effective_button = button
            .or(self.pressed_button)
            .unwrap_or(PointerButton::Left);
        let (event_type, cg_button) =
            if phase == PointerPhase::Move && button.is_none() && self.pressed_button.is_none() {
                (CGEventType::MouseMoved, CGMouseButton::Left)
            } else {
                pointer_event_type(phase, effective_button)
            };
        let event = CGEvent::new_mouse_event(self.source.clone(), event_type, point, cg_button)
            .map_err(|_| native("pointer event creation failed"))?;
        event.set_flags(modifier_flags(modifiers));

        if !self.held.is_empty() && matches!(phase, PointerPhase::Move | PointerPhase::Up) {
            // A drag is not a click: a press after it starts over.
            self.clicks.moved((point.x, point.y));
        }
        let (click_state, click_group) = match phase {
            PointerPhase::Down => {
                let count = self
                    .clicks
                    .press(effective_button, (point.x, point.y), Instant::now());
                if count == 1 {
                    // One click group spans a whole multi-click, as the
                    // tool paths' double-clicks do.
                    self.click_group_id = self.click_group_id.wrapping_add(1).max(1);
                }
                let press = HeldPress {
                    button: effective_button,
                    click_state: i64::from(count),
                    click_group: self.click_group_id,
                };
                self.held.retain(|held| held.button != effective_button);
                self.held.push(press);
                (Some(press.click_state), press.click_group)
            }
            PointerPhase::Up | PointerPhase::Cancel => {
                if phase == PointerPhase::Cancel {
                    self.clicks.reset();
                }
                let released = self
                    .held
                    .iter()
                    .position(|held| held.button == effective_button)
                    .map(|index| self.held.remove(index));
                (
                    Some(released.map_or(1, |held| held.click_state)),
                    released.map_or(self.click_group_id, |held| held.click_group),
                )
            }
            PointerPhase::Move => (
                None,
                self.held
                    .iter()
                    .find(|held| held.button == effective_button)
                    .map_or(self.click_group_id, |held| held.click_group),
            ),
        };
        if let Some(click_state) = click_state {
            event.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, click_state);
        }
        self.pressed_button = self.held.last().map(|held| held.button);
        Ok(PointerSample {
            event,
            window_local,
            button: effective_button,
            click_state,
            click_group,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn scroll(
        &mut self,
        x_normalized: f64,
        y_normalized: f64,
        delta_x: f64,
        delta_y: f64,
        phase: GesturePhase,
        momentum_phase: GesturePhase,
        precise: bool,
    ) -> Result<()> {
        let (point, window_local) = self.resolve_point(x_normalized, y_normalized)?;
        self.scroll_residual_x += delta_x;
        self.scroll_residual_y += delta_y;
        let integral_x = extract_integral(&mut self.scroll_residual_x);
        let integral_y = extract_integral(&mut self.scroll_residual_y);

        // Preserve zero-delta phase transitions. AppKit uses the ended/cancelled
        // event to stop momentum and rubber-banding even when its delta is zero.
        if integral_x == 0
            && integral_y == 0
            && phase == GesturePhase::None
            && momentum_phase == GesturePhase::None
        {
            return Ok(());
        }

        let units = if precise {
            ScrollEventUnit::PIXEL
        } else {
            ScrollEventUnit::LINE
        };
        let event =
            CGEvent::new_scroll_event(self.source.clone(), units, 2, integral_y, integral_x, 0)
                .map_err(|_| native("scroll event creation failed"))?;
        event.set_integer_value_field(
            EventField::SCROLL_WHEEL_EVENT_IS_CONTINUOUS,
            i64::from(precise),
        );
        event.set_integer_value_field(SCROLL_PHASE_FIELD, scroll_phase_value(phase));
        event.set_integer_value_field(
            SCROLL_MOMENTUM_PHASE_FIELD,
            momentum_phase_value(momentum_phase),
        );
        unsafe { CGEventSetLocation(event.as_ptr().cast(), point.x, point.y) };

        if self.is_foreground() {
            event.post(CGEventTapLocation::HID);
        } else {
            super::mouse::post_mouse_event(
                self.config.pid,
                &event,
                Some(window_local),
                Some(self.config.window_id),
                Some(self.click_group_id),
                0,
                0,
                0,
            );
        }
        Ok(())
    }

    fn resolve_point(&self, x: f64, y: f64) -> Result<(CGPoint, (f64, f64))> {
        let local = (x * self.bounds.width, y * self.bounds.height);
        Ok((
            CGPoint::new(self.bounds.x + local.0, self.bounds.y + local.1),
            local,
        ))
    }

    fn refresh_bounds_if_due(&mut self) -> Result<()> {
        // Window enumeration is substantially more expensive than event
        // creation. A short cache preserves resize responsiveness without
        // putting a WindowServer round trip on every pointer sample.
        if self.config.region.is_none()
            && self.last_bounds_refresh.elapsed() >= Duration::from_millis(100)
        {
            self.bounds = target_window_bounds(&self.config)?;
            self.last_bounds_refresh = Instant::now();
        }
        Ok(())
    }

    fn post_keyboard(&self, event: &CGEvent) {
        if self.is_foreground() {
            event.post(CGEventTapLocation::HID);
        } else {
            super::keyboard::post_keyboard_event(self.config.pid, event);
        }
    }

    /// Post a pointer event; `click_state` is the click count of a press or
    /// release (`None` for a move or drag), `click_group` its click group.
    fn post_pointer(
        &self,
        event: &CGEvent,
        window_local: (f64, f64),
        button: PointerButton,
        click_state: Option<i64>,
        click_group: i64,
    ) {
        if self.is_foreground() {
            event.post(CGEventTapLocation::HID);
        } else {
            super::mouse::post_mouse_event(
                self.config.pid,
                event,
                Some(window_local),
                Some(self.config.window_id),
                Some(click_group),
                click_state.unwrap_or(0),
                pointer_button_number(button),
                if click_state.is_some() { 3 } else { 0 },
            );
        }
    }

    fn is_foreground(&self) -> bool {
        self.config.delivery_mode == InteractiveDeliveryMode::PersistentForeground
    }
}

/// The user's double-click interval from System Settings, as AppKit applies
/// it (`com.apple.mouse.doubleClickThreshold`); half a second when unset.
fn double_click_interval() -> Duration {
    let seconds = unsafe { objc2_app_kit::NSEvent::doubleClickInterval() };
    if seconds.is_finite() && seconds > 0.0 {
        Duration::from_secs_f64(seconds)
    } else {
        Duration::from_millis(500)
    }
}

fn modifier_flags(modifiers: &[Modifier]) -> CGEventFlags {
    modifiers
        .iter()
        .fold(CGEventFlags::CGEventFlagNull, |flags, modifier| {
            flags
                | match modifier {
                    Modifier::Command => CGEventFlags::CGEventFlagCommand,
                    Modifier::Shift => CGEventFlags::CGEventFlagShift,
                    Modifier::Option => CGEventFlags::CGEventFlagAlternate,
                    Modifier::Control => CGEventFlags::CGEventFlagControl,
                    Modifier::Function => CGEventFlags::CGEventFlagSecondaryFn,
                }
        })
}

fn pointer_event_type(phase: PointerPhase, button: PointerButton) -> (CGEventType, CGMouseButton) {
    match (phase, button) {
        (PointerPhase::Down, PointerButton::Left) => {
            (CGEventType::LeftMouseDown, CGMouseButton::Left)
        }
        (PointerPhase::Up | PointerPhase::Cancel, PointerButton::Left) => {
            (CGEventType::LeftMouseUp, CGMouseButton::Left)
        }
        (PointerPhase::Move, PointerButton::Left) => {
            (CGEventType::LeftMouseDragged, CGMouseButton::Left)
        }
        (PointerPhase::Down, PointerButton::Right) => {
            (CGEventType::RightMouseDown, CGMouseButton::Right)
        }
        (PointerPhase::Up | PointerPhase::Cancel, PointerButton::Right) => {
            (CGEventType::RightMouseUp, CGMouseButton::Right)
        }
        (PointerPhase::Move, PointerButton::Right) => {
            (CGEventType::RightMouseDragged, CGMouseButton::Right)
        }
        (PointerPhase::Down, PointerButton::Middle) => {
            (CGEventType::OtherMouseDown, CGMouseButton::Center)
        }
        (PointerPhase::Up | PointerPhase::Cancel, PointerButton::Middle) => {
            (CGEventType::OtherMouseUp, CGMouseButton::Center)
        }
        (PointerPhase::Move, PointerButton::Middle) => {
            (CGEventType::OtherMouseDragged, CGMouseButton::Center)
        }
    }
}

fn pointer_button_number(button: PointerButton) -> i64 {
    match button {
        PointerButton::Left => 0,
        PointerButton::Right => 1,
        PointerButton::Middle => 2,
    }
}

fn text_event_chunks(text: &str) -> Vec<Vec<u16>> {
    let mut chunks = Vec::new();
    let mut current = Vec::with_capacity(TEXT_EVENT_UTF16_UNITS);
    for character in text.chars() {
        let mut encoded = [0_u16; 2];
        let units = character.encode_utf16(&mut encoded);
        if !current.is_empty() && current.len() + units.len() > TEXT_EVENT_UTF16_UNITS {
            chunks.push(std::mem::take(&mut current));
            current = Vec::with_capacity(TEXT_EVENT_UTF16_UNITS);
        }
        current.extend_from_slice(units);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

fn scroll_phase_value(phase: GesturePhase) -> i64 {
    match phase {
        GesturePhase::None => 0,
        GesturePhase::MayBegin => 128,
        GesturePhase::Began => 1,
        GesturePhase::Changed => 2,
        GesturePhase::Ended => 4,
        GesturePhase::Cancelled => 8,
    }
}

fn momentum_phase_value(phase: GesturePhase) -> i64 {
    match phase {
        GesturePhase::None => 0,
        GesturePhase::Began | GesturePhase::MayBegin => 1,
        GesturePhase::Changed => 2,
        GesturePhase::Ended | GesturePhase::Cancelled => 3,
    }
}

fn native(message: &str) -> InteractiveInputError {
    InteractiveInputError::Native(message.to_owned())
}

extern "C" {
    fn CGEventSetLocation(event: *mut std::ffi::c_void, x: f64, y: f64);
}

/// Key code for a key name sent by a viewer.
///
/// The tool key table treats `delete` as Backspace, which is right for an
/// agent's `press_key`. A person's live keystrokes arrive with the DOM key
/// names, where `Delete` is forward delete and `Backspace` is its own key, so
/// `delete` resolves to the forward-delete key here.
fn interactive_key_code(key: &str) -> anyhow::Result<u16> {
    if key.trim().eq_ignore_ascii_case("delete") {
        return super::keyboard::key_name_to_code("forward_delete");
    }
    super::keyboard::key_name_to_code(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_regions_need_foreground_delivery() {
        let mut config = InteractiveInputConfig::display(0.0, 0.0, 1024.0, 768.0);
        assert!(validate_config(&config).is_ok());
        config.delivery_mode = InteractiveDeliveryMode::Background;
        assert!(matches!(
            validate_config(&config),
            Err(InteractiveInputError::WouldRequireActivation(_))
        ));
        let empty = InteractiveInputConfig::display(0.0, 0.0, 0.0, 768.0);
        assert!(matches!(
            validate_config(&empty),
            Err(InteractiveInputError::InvalidTarget(_))
        ));
    }

    #[test]
    fn display_regions_map_normalized_points_to_global_points() {
        // A secondary display left of the main one, at 1440x900 points.
        let config = InteractiveInputConfig::display(-1440.0, 0.0, 1440.0, 900.0);
        let bounds = target_window_bounds(&config).unwrap();
        let source = CGEventSource::new(CGEventSourceStateID::Private).unwrap();
        let state = NativeInputState::new(config, source, bounds);
        let (point, local) = state.resolve_point(0.5, 0.25).unwrap();
        assert_eq!((point.x, point.y), (-720.0, 225.0));
        assert_eq!(local, (720.0, 225.0));
        assert!(state.is_foreground());
        assert!(
            state.prepare_target().is_ok(),
            "a display activates nothing"
        );
    }

    #[test]
    fn repeated_presses_at_one_spot_carry_the_click_count() {
        let config = InteractiveInputConfig::display(0.0, 0.0, 1024.0, 768.0);
        let bounds = target_window_bounds(&config).unwrap();
        let source = CGEventSource::new(CGEventSourceStateID::Private).unwrap();
        let mut state = NativeInputState::new(config, source, bounds);
        let press = |state: &mut NativeInputState, phase, x, y| {
            let sample = state
                .pointer_event(phase, Some(PointerButton::Left), x, y, &[])
                .unwrap();
            let field = sample
                .event
                .get_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE);
            assert_eq!(
                sample.click_state,
                Some(field),
                "the event carries the stamped count"
            );
            field
        };

        assert_eq!(press(&mut state, PointerPhase::Down, 0.5, 0.5), 1);
        assert_eq!(press(&mut state, PointerPhase::Up, 0.5, 0.5), 1);
        let group = state.click_group_id;
        assert_eq!(press(&mut state, PointerPhase::Down, 0.5, 0.5), 2);
        assert_eq!(press(&mut state, PointerPhase::Up, 0.5, 0.5), 2);
        assert_eq!(press(&mut state, PointerPhase::Down, 0.5, 0.5), 3);
        assert_eq!(press(&mut state, PointerPhase::Up, 0.5, 0.5), 3);
        assert_eq!(state.click_group_id, group, "a multi-click is one group");

        assert_eq!(press(&mut state, PointerPhase::Down, 0.1, 0.1), 1);
        assert_eq!(press(&mut state, PointerPhase::Up, 0.1, 0.1), 1);
        assert_ne!(state.click_group_id, group, "a new sequence is a new group");

        let moved = state
            .pointer_event(PointerPhase::Move, None, 0.2, 0.2, &[])
            .unwrap();
        assert_eq!(moved.click_state, None, "a move carries no click count");
        assert_eq!(
            moved
                .event
                .get_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE),
            0
        );
    }

    #[test]
    fn a_drag_does_not_count_toward_the_next_click() {
        let config = InteractiveInputConfig::display(0.0, 0.0, 1024.0, 768.0);
        let bounds = target_window_bounds(&config).unwrap();
        let source = CGEventSource::new(CGEventSourceStateID::Private).unwrap();
        let mut state = NativeInputState::new(config, source, bounds);
        let mut sample = |phase, x, y| {
            state
                .pointer_event(phase, Some(PointerButton::Left), x, y, &[])
                .unwrap()
                .click_state
        };

        assert_eq!(sample(PointerPhase::Down, 0.5, 0.5), Some(1));
        assert_eq!(sample(PointerPhase::Move, 0.6, 0.5), None);
        assert_eq!(sample(PointerPhase::Up, 0.6, 0.5), Some(1));
        assert_eq!(sample(PointerPhase::Down, 0.5, 0.5), Some(1));
    }

    #[test]
    fn each_held_button_releases_with_its_own_count() {
        let config = InteractiveInputConfig::display(0.0, 0.0, 1024.0, 768.0);
        let bounds = target_window_bounds(&config).unwrap();
        let source = CGEventSource::new(CGEventSourceStateID::Private).unwrap();
        let mut state = NativeInputState::new(config, source, bounds);
        let mut sample = |phase, button| {
            let sample = state
                .pointer_event(phase, Some(button), 0.5, 0.5, &[])
                .unwrap();
            (sample.click_state, sample.click_group)
        };

        sample(PointerPhase::Down, PointerButton::Left);
        sample(PointerPhase::Up, PointerButton::Left);
        let (left, left_group) = sample(PointerPhase::Down, PointerButton::Left);
        assert_eq!(left, Some(2));
        let (right, right_group) = sample(PointerPhase::Down, PointerButton::Right);
        assert_eq!(right, Some(1));
        assert_ne!(right_group, left_group);
        assert_eq!(
            sample(PointerPhase::Move, PointerButton::Left),
            (None, left_group),
            "a drag of the first button stays in its group"
        );
        assert_eq!(
            sample(PointerPhase::Up, PointerButton::Left),
            (Some(2), left_group)
        );
        assert_eq!(
            sample(PointerPhase::Up, PointerButton::Right),
            (Some(1), right_group)
        );
    }

    #[test]
    fn a_viewers_delete_key_is_forward_delete_and_backspace_stays_backspace() {
        assert_eq!(interactive_key_code("delete").unwrap(), 117);
        assert_eq!(interactive_key_code("Delete").unwrap(), 117);
        assert_eq!(interactive_key_code("backspace").unwrap(), 51);
        assert_eq!(interactive_key_code("enter").unwrap(), 36);
    }

    #[test]
    fn maps_native_scroll_phases() {
        assert_eq!(scroll_phase_value(GesturePhase::MayBegin), 128);
        assert_eq!(scroll_phase_value(GesturePhase::Began), 1);
        assert_eq!(scroll_phase_value(GesturePhase::Changed), 2);
        assert_eq!(scroll_phase_value(GesturePhase::Ended), 4);
        assert_eq!(momentum_phase_value(GesturePhase::Changed), 2);
        assert_eq!(momentum_phase_value(GesturePhase::Ended), 3);
    }

    #[test]
    fn text_chunks_do_not_split_surrogate_pairs() {
        let chunks = text_event_chunks(&format!("{}😀", "a".repeat(19)));
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].len(), 19);
        assert_eq!(chunks[1], "😀".encode_utf16().collect::<Vec<_>>());
    }
}
