// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Who has the foreground and the key focus on macOS, and what the driver
//! undoes to leave both with the user. The adapters in `key_focus_guard`,
//! `focus_steal` and `input` supply the native reads and requests. This module
//! asks the system for nothing, so its tests run on any host.
//!
//! Isolation, its eras and each action's [`UndoWatch`] belong to every OS and
//! stay in `cua_driver_core::desktop_state`. Everything here sits behind one
//! lock and one condition, and no lock of the desktop is taken under it.
//!
//! [`UndoWatch`]: cua_driver_core::desktop_state::UndoWatch

use std::sync::{Condvar, LazyLock, Mutex, MutexGuard, PoisonError, TryLockError};
use std::thread::ThreadId;

pub mod front;
pub mod held_app;
pub mod key_focus;
pub mod undo;

static FOCUS: LazyLock<FocusState> = LazyLock::new(FocusState::default);

/// The one focus state of the process.
pub fn focus_state() -> &'static FocusState {
    &FOCUS
}

/// What the driver holds or may undo now.
#[derive(Default)]
pub struct FocusState {
    state: Mutex<State>,
    /// Serializes native window-order restores across watcher threads.
    restore: Mutex<()>,
    /// The turn or the held app changed.
    changed: Condvar,
}

#[derive(Default)]
struct State {
    rights: undo::Rights,
    keys: key_focus::Keys,
    held_app: Option<held_app::HeldApp>,
    /// The thread with the right to move the foreground.
    turn: Option<ThreadId>,
}

fn unpoisoned<T>(locked: Result<T, PoisonError<T>>) -> T {
    locked.unwrap_or_else(PoisonError::into_inner)
}

impl FocusState {
    fn lock(&self) -> MutexGuard<'_, State> {
        unpoisoned(self.state.lock())
    }

    /// `None` while another thread restores a window order.
    fn try_restore(&self) -> Option<MutexGuard<'_, ()>> {
        match self.restore.try_lock() {
            Err(TryLockError::WouldBlock) => None,
            Err(TryLockError::Poisoned(held)) => Some(held.into_inner()),
            Ok(held) => Some(held),
        }
    }
}
