// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Input delegation to cua-driver.
//!
//! cua-spacesd performs no input injection of its own. This module only
//! translates between the RCDP/cua.env contracts and cua-driver's
//! cross-platform input contract (`cua_driver_core::interactive_input`),
//! whose native sessions live in the cua-driver platform crates:
//!
//! - interactive media-plane batches: `platform_macos::input::interactive` and
//!   `platform_linux::input::interactive`;
//! - targeted one-shot pointer/keyboard delivery (Linux gRPC Computer service
//!   and media-plane actions): `platform_linux::input::targeted`;
//! - everything else goes through the cua-driver tool registry.
//!
//! What stays here is targeting (catalog handles → native ids), leases,
//! session policy, and error mapping.

// Windows has no cua-driver interactive session yet; only the policy and
// error mapping are used there.
#![cfg_attr(target_os = "windows", allow(dead_code))]

use cua_driver_core::interactive_input as drv;
use cua_media_protocol::{
    InputGesturePhase, InputKeyState, InputModifier, InputPointerButton, InputPointerPhase,
    InteractiveInputBatch, InteractiveInputEvent, SessionPolicy,
};
#[cfg(any(target_os = "macos", target_os = "linux", test))]
use cua_spacesd_provider_api::InteractiveInputLease;
use cua_spacesd_provider_api::{InteractiveInputOutcome, ProviderError, ProviderErrorCode};

/// Whether AUTO may fall back to foreground (moves the real pointer and may
/// activate the window) when background delivery cannot reach the target. On
/// by default: the spacesd runs in a sandbox session with no competing
/// local user. `CUA_ENV_AUTO_FOREGROUND=0` turns it off (shared desktops), and
/// AUTO then fails with `WouldRequireActivation`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn auto_foreground_allowed() -> bool {
    !matches!(
        std::env::var("CUA_ENV_AUTO_FOREGROUND").as_deref(),
        Ok("0") | Ok("false") | Ok("no") | Ok("never")
    )
}

/// The interactive delivery mode a session policy grants (`None`: view only).
pub(crate) fn interactive_mode(policy: SessionPolicy) -> Option<drv::InteractiveDeliveryMode> {
    match policy {
        SessionPolicy::ViewOnly => None,
        SessionPolicy::BackgroundOnly => Some(drv::InteractiveDeliveryMode::Background),
        SessionPolicy::AllowActivation => Some(drv::InteractiveDeliveryMode::PersistentForeground),
    }
}

/// The targeted delivery a session policy grants for one-shot actions.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn targeted_delivery(policy: SessionPolicy) -> drv::TargetedDelivery {
    match policy {
        SessionPolicy::AllowActivation => drv::TargetedDelivery::Foreground,
        _ => drv::TargetedDelivery::Background,
    }
}

pub(crate) fn interactive_error(error: drv::InteractiveInputError) -> ProviderError {
    use drv::InteractiveInputError as E;
    let code = match &error {
        E::InvalidTarget(_) | E::Closed => ProviderErrorCode::TargetUnavailable,
        E::WouldRequireActivation(_) => ProviderErrorCode::WouldRequireActivation,
        E::InvalidBatch(_) | E::Backpressure | E::Native(_) => ProviderErrorCode::DeliveryFailed,
    };
    ProviderError::new(code, error.to_string())
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn targeted_error(error: drv::TargetedInputError) -> ProviderError {
    use drv::TargetedInputError as E;
    let code = match &error {
        E::WouldRequireActivation(_) => ProviderErrorCode::WouldRequireActivation,
        E::TargetUnavailable(_) => ProviderErrorCode::TargetUnavailable,
        E::Unsupported(_) => ProviderErrorCode::Unsupported,
        E::DeliveryFailed(_) => ProviderErrorCode::DeliveryFailed,
    };
    ProviderError::new(code, error.to_string())
}

fn unsupported_input(message: &str) -> ProviderError {
    ProviderError::new(ProviderErrorCode::Unsupported, message)
}

/// Protocol interactive events → cua-driver interactive events.
pub(crate) fn driver_batch(
    batch: &InteractiveInputBatch,
) -> Result<drv::InteractiveInputBatch, ProviderError> {
    Ok(drv::InteractiveInputBatch {
        first_sequence: batch.first_sequence,
        events: batch
            .events
            .iter()
            .map(driver_event)
            .collect::<Result<Vec<_>, _>>()?,
    })
}

fn driver_event(
    event: &InteractiveInputEvent,
) -> Result<drv::InteractiveInputEvent, ProviderError> {
    let map_modifiers = |modifiers: &[InputModifier]| {
        modifiers
            .iter()
            .map(|modifier| match modifier {
                InputModifier::Command => Ok(drv::Modifier::Command),
                InputModifier::Shift => Ok(drv::Modifier::Shift),
                InputModifier::Option => Ok(drv::Modifier::Option),
                InputModifier::Control => Ok(drv::Modifier::Control),
                InputModifier::Function => Ok(drv::Modifier::Function),
                InputModifier::Unknown => Err(unsupported_input("unknown modifier")),
            })
            .collect::<Result<Vec<_>, _>>()
    };
    let map_phase = |phase: InputGesturePhase| match phase {
        InputGesturePhase::None => Ok(drv::GesturePhase::None),
        InputGesturePhase::MayBegin => Ok(drv::GesturePhase::MayBegin),
        InputGesturePhase::Began => Ok(drv::GesturePhase::Began),
        InputGesturePhase::Changed => Ok(drv::GesturePhase::Changed),
        InputGesturePhase::Ended => Ok(drv::GesturePhase::Ended),
        InputGesturePhase::Cancelled => Ok(drv::GesturePhase::Cancelled),
        InputGesturePhase::Unknown => Err(unsupported_input("unknown scroll phase")),
    };

    Ok(match event {
        InteractiveInputEvent::TextCommit { text } => {
            drv::InteractiveInputEvent::TextCommit { text: text.clone() }
        }
        InteractiveInputEvent::Key {
            key,
            state,
            modifiers,
            repeat,
        } => drv::InteractiveInputEvent::Key {
            key: key.clone(),
            state: match state {
                InputKeyState::Down => drv::KeyState::Down,
                InputKeyState::Up => drv::KeyState::Up,
                InputKeyState::Unknown => return Err(unsupported_input("unknown key state")),
            },
            modifiers: map_modifiers(modifiers)?,
            repeat: *repeat,
        },
        InteractiveInputEvent::Pointer {
            phase,
            button,
            x_normalized,
            y_normalized,
            modifiers,
        } => drv::InteractiveInputEvent::Pointer {
            phase: match phase {
                InputPointerPhase::Move => drv::PointerPhase::Move,
                InputPointerPhase::Down => drv::PointerPhase::Down,
                InputPointerPhase::Up => drv::PointerPhase::Up,
                InputPointerPhase::Cancel => drv::PointerPhase::Cancel,
                InputPointerPhase::Unknown => {
                    return Err(unsupported_input("unknown pointer phase"));
                }
            },
            button: match button {
                None => None,
                Some(InputPointerButton::Left) => Some(drv::PointerButton::Left),
                Some(InputPointerButton::Right) => Some(drv::PointerButton::Right),
                Some(InputPointerButton::Middle) => Some(drv::PointerButton::Middle),
                Some(InputPointerButton::Unknown) => {
                    return Err(unsupported_input("unknown pointer button"));
                }
            },
            x_normalized: *x_normalized,
            y_normalized: *y_normalized,
            modifiers: map_modifiers(modifiers)?,
        },
        InteractiveInputEvent::Scroll {
            x_normalized,
            y_normalized,
            delta_x,
            delta_y,
            phase,
            momentum_phase,
            precise,
        } => drv::InteractiveInputEvent::Scroll {
            x_normalized: *x_normalized,
            y_normalized: *y_normalized,
            delta_x: *delta_x,
            delta_y: *delta_y,
            phase: map_phase(*phase)?,
            momentum_phase: map_phase(*momentum_phase)?,
            precise: *precise,
        },
    })
}

fn outcome(receipt: drv::InteractiveInputReceipt) -> InteractiveInputOutcome {
    InteractiveInputOutcome {
        through_sequence: receipt.through_sequence,
        event_count: receipt.event_count,
        dispatch_micros: receipt.dispatch_micros,
    }
}

/// A cua-driver input session that does not know what it holds down.
#[cfg(any(target_os = "macos", test))]
pub(crate) trait DriverSession: Send + Sync + 'static {
    fn dispatch(
        &self,
        batch: drv::InteractiveInputBatch,
    ) -> Result<drv::InteractiveInputReceipt, drv::InteractiveInputError>;
}

#[cfg(target_os = "macos")]
impl DriverSession for platform_macos::input::InteractiveInputSession {
    fn dispatch(
        &self,
        batch: drv::InteractiveInputBatch,
    ) -> Result<drv::InteractiveInputReceipt, drv::InteractiveInputError> {
        Self::dispatch(self, batch)
    }
}

/// The keys and buttons a session has pressed and not let go of.
#[cfg(any(target_os = "macos", test))]
#[derive(Default)]
struct Held {
    keys: Vec<String>,
    buttons: Vec<drv::PointerButton>,
    /// The last pointer position (normalized).
    point: (f64, f64),
}

#[cfg(any(target_os = "macos", test))]
impl Held {
    fn press(&mut self, event: &drv::InteractiveInputEvent) {
        match event {
            drv::InteractiveInputEvent::Key {
                key,
                state: drv::KeyState::Down,
                ..
            } if !self.keys.iter().any(|k| k.eq_ignore_ascii_case(key)) => {
                self.keys.push(key.clone());
            }
            drv::InteractiveInputEvent::Pointer {
                phase,
                button,
                x_normalized,
                y_normalized,
                ..
            } => {
                self.point = (*x_normalized, *y_normalized);
                // The driver presses the left button when none is named.
                let button = button.unwrap_or(drv::PointerButton::Left);
                if *phase == drv::PointerPhase::Down && !self.buttons.contains(&button) {
                    self.buttons.push(button);
                }
            }
            _ => {}
        }
    }

    fn release(&mut self, event: &drv::InteractiveInputEvent) {
        match event {
            drv::InteractiveInputEvent::Key {
                key,
                state: drv::KeyState::Up,
                ..
            } => self.keys.retain(|k| !k.eq_ignore_ascii_case(key)),
            drv::InteractiveInputEvent::Pointer {
                phase: drv::PointerPhase::Up | drv::PointerPhase::Cancel,
                button,
                ..
            } => match button {
                Some(button) => self.buttons.retain(|b| b != button),
                // Without a name it is the last one pressed.
                None => drop(self.buttons.pop()),
            },
            _ => {}
        }
    }

    /// What lets go of everything, the last pressed first.
    fn take_releases(&mut self) -> Vec<drv::InteractiveInputEvent> {
        let (x_normalized, y_normalized) = self.point;
        let buttons = std::mem::take(&mut self.buttons).into_iter().rev();
        let keys = std::mem::take(&mut self.keys).into_iter().rev();
        buttons
            .map(|button| drv::InteractiveInputEvent::Pointer {
                phase: drv::PointerPhase::Cancel,
                button: Some(button),
                x_normalized,
                y_normalized,
                modifiers: Vec::new(),
            })
            .chain(keys.map(|key| drv::InteractiveInputEvent::Key {
                key,
                state: drv::KeyState::Up,
                modifiers: Vec::new(),
                repeat: false,
            }))
            .collect()
    }
}

/// An interactive lease over one cua-driver input session that posts what it
/// is given and no more (macOS). The lease remembers what is held down, so
/// that a viewer that leaves in the middle of a press leaves nothing pressed.
#[cfg(any(target_os = "macos", test))]
pub(crate) struct HoldingLease<S: DriverSession> {
    session: S,
    /// Locked while a batch is delivered: a release must not overtake one.
    held: std::sync::Mutex<Held>,
}

#[cfg(any(target_os = "macos", test))]
impl<S: DriverSession> HoldingLease<S> {
    pub(crate) fn new(session: S) -> Self {
        Self {
            session,
            held: std::sync::Mutex::default(),
        }
    }

    fn held(&self) -> std::sync::MutexGuard<'_, Held> {
        self.held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[cfg(any(target_os = "macos", test))]
impl<S: DriverSession> InteractiveInputLease for HoldingLease<S> {
    fn dispatch(
        &self,
        batch: &InteractiveInputBatch,
    ) -> Result<InteractiveInputOutcome, ProviderError> {
        tracing::debug!(
            target: "cua_spacesd_client::host_input",
            first_sequence = batch.first_sequence,
            event_count = batch.events.len(),
            "dispatching interactive input through cua-driver"
        );
        let batch = driver_batch(batch)?;
        let events = batch.events.clone();
        let mut held = self.held();
        let result = self.session.dispatch(batch);
        for event in &events {
            // A batch that failed may have been delivered in part: what it
            // presses may be down, and what it lets go of may not be up.
            held.press(event);
            if result.is_ok() {
                held.release(event);
            }
        }
        result.map(outcome).map_err(interactive_error)
    }

    fn release_all(&self) {
        let mut held = self.held();
        // One batch each: a release that fails does not stop the others.
        for event in held.take_releases() {
            let batch = drv::InteractiveInputBatch {
                first_sequence: 0,
                events: vec![event],
            };
            if let Err(error) = self.session.dispatch(batch) {
                tracing::warn!(
                    target: "cua_spacesd_client::host_input",
                    %error,
                    "a held key or button could not be released"
                );
            }
        }
    }
}

#[cfg(any(target_os = "macos", test))]
impl<S: DriverSession> Drop for HoldingLease<S> {
    fn drop(&mut self) {
        self.release_all();
    }
}

/// An interactive lease over one cua-driver Linux (X11) input session.
#[cfg(target_os = "linux")]
pub(crate) struct LinuxLease(
    pub(crate) platform_linux::input::interactive::InteractiveInputSession,
);

#[cfg(target_os = "linux")]
impl InteractiveInputLease for LinuxLease {
    fn dispatch(
        &self,
        batch: &InteractiveInputBatch,
    ) -> Result<InteractiveInputOutcome, ProviderError> {
        self.0
            .dispatch(&driver_batch(batch)?)
            .map(outcome)
            .map_err(interactive_error)
    }

    fn release_all(&self) {
        self.0.release_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_events_map_to_driver_events() {
        let batch = InteractiveInputBatch {
            session_id: cua_media_protocol::WindowSessionId(String::new()),
            first_sequence: 3,
            events: vec![
                InteractiveInputEvent::Key {
                    key: "a".into(),
                    state: InputKeyState::Down,
                    modifiers: vec![InputModifier::Shift],
                    repeat: false,
                },
                InteractiveInputEvent::Pointer {
                    phase: InputPointerPhase::Down,
                    button: Some(InputPointerButton::Right),
                    x_normalized: 0.25,
                    y_normalized: 0.5,
                    modifiers: Vec::new(),
                },
            ],
        };
        let mapped = driver_batch(&batch).unwrap();
        assert_eq!(mapped.first_sequence, 3);
        assert_eq!(
            mapped.events[0],
            drv::InteractiveInputEvent::Key {
                key: "a".into(),
                state: drv::KeyState::Down,
                modifiers: vec![drv::Modifier::Shift],
                repeat: false,
            }
        );
        let unknown = InteractiveInputBatch {
            session_id: cua_media_protocol::WindowSessionId(String::new()),
            first_sequence: 0,
            events: vec![InteractiveInputEvent::Key {
                key: "a".into(),
                state: InputKeyState::Unknown,
                modifiers: Vec::new(),
                repeat: false,
            }],
        };
        assert_eq!(
            driver_batch(&unknown).unwrap_err().code,
            ProviderErrorCode::Unsupported
        );
    }

    /// Records what reaches the driver; refuses keys named `bad`.
    #[derive(Clone, Default)]
    struct FakeSession(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

    impl DriverSession for FakeSession {
        fn dispatch(
            &self,
            batch: drv::InteractiveInputBatch,
        ) -> Result<drv::InteractiveInputReceipt, drv::InteractiveInputError> {
            let through_sequence = drv::validate_batch(&batch)?;
            for event in &batch.events {
                let line = match event {
                    drv::InteractiveInputEvent::Key { key, .. } if key == "bad" => {
                        return Err(drv::InteractiveInputError::Native("refused".into()));
                    }
                    drv::InteractiveInputEvent::Key { key, state, .. } => {
                        format!("{key} {state:?}")
                    }
                    drv::InteractiveInputEvent::Pointer {
                        phase,
                        button,
                        x_normalized,
                        y_normalized,
                        ..
                    } => format!("{button:?} {phase:?} {x_normalized},{y_normalized}"),
                    other => format!("{other:?}"),
                };
                self.0.lock().unwrap().push(line);
            }
            Ok(drv::InteractiveInputReceipt {
                through_sequence,
                event_count: batch.events.len(),
                dispatch_micros: 0,
            })
        }
    }

    impl FakeSession {
        fn take(&self) -> Vec<String> {
            std::mem::take(&mut *self.0.lock().unwrap())
        }
    }

    fn key(key: &str, state: InputKeyState) -> InteractiveInputEvent {
        InteractiveInputEvent::Key {
            key: key.into(),
            state,
            modifiers: Vec::new(),
            repeat: false,
        }
    }

    fn pointer(
        phase: InputPointerPhase,
        button: Option<InputPointerButton>,
    ) -> InteractiveInputEvent {
        InteractiveInputEvent::Pointer {
            phase,
            button,
            x_normalized: 0.25,
            y_normalized: 0.5,
            modifiers: Vec::new(),
        }
    }

    fn batch(events: Vec<InteractiveInputEvent>) -> InteractiveInputBatch {
        InteractiveInputBatch {
            session_id: cua_media_protocol::WindowSessionId(String::new()),
            first_sequence: 1,
            events,
        }
    }

    #[test]
    fn releasing_a_lease_lets_go_of_what_it_holds_down() {
        let session = FakeSession::default();
        let lease = HoldingLease::new(session.clone());
        lease
            .dispatch(&batch(vec![
                key("Shift", InputKeyState::Down),
                key("a", InputKeyState::Down),
                key("a", InputKeyState::Up),
                pointer(InputPointerPhase::Down, Some(InputPointerButton::Left)),
                pointer(InputPointerPhase::Move, None),
            ]))
            .unwrap();
        session.take();
        lease.release_all();
        assert_eq!(session.take(), ["Some(Left) Cancel 0.25,0.5", "Shift Up"]);
        // Nothing is held any more.
        lease.release_all();
        drop(lease);
        assert!(session.take().is_empty());
    }

    #[test]
    fn a_dropped_lease_lets_go_too() {
        let session = FakeSession::default();
        let lease = HoldingLease::new(session.clone());
        lease
            .dispatch(&batch(vec![pointer(InputPointerPhase::Down, None)]))
            .unwrap();
        session.take();
        drop(lease);
        assert_eq!(session.take(), ["Some(Left) Cancel 0.25,0.5"]);
    }

    #[test]
    fn a_batch_that_fails_half_way_leaves_nothing_held() {
        let session = FakeSession::default();
        let lease = HoldingLease::new(session.clone());
        lease
            .dispatch(&batch(vec![key("control", InputKeyState::Down)]))
            .unwrap();
        let failed = lease.dispatch(&batch(vec![
            key("alt", InputKeyState::Down),
            key("bad", InputKeyState::Down),
            key("control", InputKeyState::Up),
        ]));
        assert!(failed.is_err());
        session.take();
        // The driver refuses `bad` again; the others are still released.
        lease.release_all();
        assert_eq!(session.take(), ["alt Up", "control Up"]);
    }
}
