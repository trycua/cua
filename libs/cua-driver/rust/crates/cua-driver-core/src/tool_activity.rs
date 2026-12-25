// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Activity hook for dispatched tools. The registry skips passive permission
//! checks, which hosts can poll without an agent working.
//!
//! macOS uses it to keep the display awake while an agent works, because the
//! screen saver and display sleep put the session behind the lock screen,
//! where no app's windows are reachable. Registered once by the platform
//! crate; a no-op when nothing is registered.

use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

type ToolActivityFn = Box<dyn Fn() + Send + Sync>;
static TOOL_ACTIVITY_FN: OnceLock<ToolActivityFn> = OnceLock::new();

/// Register the activity callback. Returns false when one is already set;
/// the first registration wins.
pub fn set_tool_activity_fn(f: impl Fn() + Send + Sync + 'static) -> bool {
    TOOL_ACTIVITY_FN.set(Box::new(f)).is_ok()
}

/// Report agent tool activity. Must stay cheap: this is on the dispatch path.
pub fn note_tool_activity() {
    if let Some(f) = TOOL_ACTIVITY_FN.get() {
        f();
    }
}

/// Something held while an agent works: taken on the first activity, given
/// back once `idle` passed without any.
pub struct IdleHold<T> {
    held: Mutex<Option<Held<T>>>,
}

struct Held<T> {
    what: T,
    last_activity: Instant,
}

impl<T: Send + 'static> IdleHold<T> {
    pub const fn new() -> Self {
        Self {
            held: Mutex::new(None),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Option<Held<T>>> {
        self.held
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Note activity: keep holding, or `take` it now and `release` it from a
    /// watcher thread once idle. A `take` that answers `None` is tried again
    /// on the next activity.
    pub fn note(
        &'static self,
        idle: Duration,
        thread_name: &str,
        take: impl FnOnce() -> Option<T>,
        release: fn(T),
    ) {
        {
            let mut held = self.lock();
            let last_activity = Instant::now();
            if let Some(held) = held.as_mut() {
                held.last_activity = last_activity;
                return;
            }
            let Some(what) = take() else { return };
            *held = Some(Held {
                what,
                last_activity,
            });
        }
        let watch = move || {
            while let Some(left) = self.release_if_idle(idle, release) {
                std::thread::sleep(left);
            }
        };
        let watcher = std::thread::Builder::new().name(thread_name.into());
        if watcher.spawn(watch).is_err() {
            let held = self.lock().take();
            if let Some(held) = held {
                release(held.what);
            }
        }
    }

    /// Release what is held if it has been idle, or answer the time left. The
    /// idle time is read and the hold taken under the same lock, so activity
    /// cannot refresh it between the decision and the release.
    fn release_if_idle(&self, idle: Duration, release: impl FnOnce(T)) -> Option<Duration> {
        let expired = {
            let mut held = self.lock();
            let left = idle.saturating_sub(held.as_ref()?.last_activity.elapsed());
            if !left.is_zero() {
                return Some(left);
            }
            held.take()?
        };
        release(expired.what);
        None
    }
}

impl<T: Send + 'static> Default for IdleHold<T> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const IDLE: Duration = Duration::from_secs(600);

    fn held(idle_for: Duration) -> IdleHold<u8> {
        IdleHold {
            held: Mutex::new(Some(Held {
                what: 7,
                last_activity: Instant::now() - idle_for,
            })),
        }
    }

    #[test]
    fn activity_before_the_release_keeps_an_expired_hold() {
        let hold = held(IDLE);
        hold.lock().as_mut().unwrap().last_activity = Instant::now();
        let left = hold.release_if_idle(IDLE, |_| panic!("released while active"));
        assert!(left.is_some_and(|left| left > Duration::ZERO && left <= IDLE));
        assert!(hold.lock().is_some());
    }

    #[test]
    fn an_idle_hold_is_released_once() {
        let hold = held(IDLE);
        let mut released = Vec::new();
        assert_eq!(hold.release_if_idle(IDLE, |what| released.push(what)), None);
        assert_eq!(hold.release_if_idle(IDLE, |what| released.push(what)), None);
        assert_eq!(released, [7]);
    }

    #[test]
    fn activity_takes_it_once_and_a_failed_take_is_tried_again() {
        static HOLD: IdleHold<u8> = IdleHold::new();
        static RELEASED: Mutex<Vec<u8>> = Mutex::new(Vec::new());
        let release = |what| RELEASED.lock().unwrap().push(what);
        let idle = Duration::from_millis(200);
        HOLD.note(idle, "test-idle-hold", || None, release);
        HOLD.note(idle, "test-idle-hold", || Some(1), release);
        HOLD.note(idle, "test-idle-hold", || panic!("already held"), release);
        assert!(RELEASED.lock().unwrap().is_empty());
        let end = Instant::now() + Duration::from_secs(5);
        while RELEASED.lock().unwrap().is_empty() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(*RELEASED.lock().unwrap(), [1]);
    }
}
