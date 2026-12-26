// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Remembers windows whose `PrintWindow` bitmap is black.
//!
//! A DirectComposition window outside the known XAML hosts makes every capture
//! pay for a full `PrintWindow`, `GetDIBits` and crop before the compositor
//! fallback reads its real pixels. A window proven black that way goes straight
//! to the fallback for a short while. The hint only reorders attempts: a
//! fallback that cannot show the window drops it and asks `PrintWindow` again.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// A window may start painting through GDI, so `PrintWindow` is asked again
/// this long after it was last proven black.
const TTL: Duration = Duration::from_secs(30);
const CAPACITY: usize = 32;

/// One window of one process run. Windows reuses both HWNDs and pids; the
/// process creation time keeps a hint from reaching their next owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WindowIdentity {
    pub hwnd: u64,
    pub pid: u32,
    pub process_started: u64,
}

struct Hint {
    window: WindowIdentity,
    size: (i32, i32),
    proven: Instant,
}

/// At most [`CAPACITY`] hints, oldest first, at most one per HWND.
pub(crate) struct BlackPrintWindows(VecDeque<Hint>);

impl BlackPrintWindows {
    pub(crate) const fn new() -> Self {
        Self(VecDeque::new())
    }

    /// Whether `window`, at `size`, was proven black within the TTL. A hint
    /// for a former owner or another size of the same HWND is dropped.
    pub(crate) fn contains(
        &mut self,
        window: WindowIdentity,
        size: (i32, i32),
        now: Instant,
    ) -> bool {
        self.0.retain(|hint| {
            now.saturating_duration_since(hint.proven) < TTL
                && (hint.window.hwnd != window.hwnd || (hint.window, hint.size) == (window, size))
        });
        self.0.iter().any(|hint| hint.window == window)
    }

    pub(crate) fn insert(&mut self, window: WindowIdentity, size: (i32, i32), now: Instant) {
        self.forget(window.hwnd);
        if self.0.len() == CAPACITY {
            self.0.pop_front();
        }
        self.0.push_back(Hint {
            window,
            size,
            proven: now,
        });
    }

    pub(crate) fn forget(&mut self, hwnd: u64) {
        self.0.retain(|hint| hint.window.hwnd != hwnd);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: (i32, i32) = (800, 600);

    fn window(hwnd: u64) -> WindowIdentity {
        WindowIdentity {
            hwnd,
            pid: 7,
            process_started: 100,
        }
    }

    #[test]
    fn a_proven_window_is_remembered_until_the_ttl() {
        let start = Instant::now();
        let mut hints = BlackPrintWindows::new();
        assert!(!hints.contains(window(1), SIZE, start));
        hints.insert(window(1), SIZE, start);
        assert!(hints.contains(window(1), SIZE, start + TTL - Duration::from_millis(1)));
        assert!(!hints.contains(window(2), SIZE, start));
        // Reading a hint does not extend it.
        assert!(!hints.contains(window(1), SIZE, start + TTL));
        assert!(hints.0.is_empty());
    }

    #[test]
    fn a_reused_handle_or_pid_and_a_resize_drop_the_hint() {
        let now = Instant::now();
        let other_pid = WindowIdentity {
            pid: 8,
            ..window(1)
        };
        let later_process = WindowIdentity {
            process_started: 101,
            ..window(1)
        };
        for (asked, size) in [
            (other_pid, SIZE),
            (later_process, SIZE),
            (window(1), (801, 600)),
        ] {
            let mut hints = BlackPrintWindows::new();
            hints.insert(window(1), SIZE, now);
            hints.insert(window(2), SIZE, now);
            assert!(!hints.contains(asked, size, now), "{asked:?} {size:?}");
            assert!(!hints.contains(window(1), SIZE, now), "dropped for good");
            assert!(hints.contains(window(2), SIZE, now), "others stay");
        }
    }

    #[test]
    fn a_failed_fallback_forgets_and_a_new_proof_replaces() {
        let start = Instant::now();
        let mut hints = BlackPrintWindows::new();
        hints.insert(window(1), SIZE, start);
        hints.forget(1);
        assert!(!hints.contains(window(1), SIZE, start));

        hints.insert(window(1), SIZE, start);
        hints.insert(window(1), (801, 600), start + TTL / 2);
        assert_eq!(hints.0.len(), 1);
        assert!(hints.contains(window(1), (801, 600), start + TTL));
    }

    #[test]
    fn the_oldest_hint_leaves_first_at_capacity() {
        let now = Instant::now();
        let mut hints = BlackPrintWindows::new();
        for hwnd in 0..=CAPACITY as u64 {
            hints.insert(window(hwnd), SIZE, now);
        }
        assert_eq!(hints.0.len(), CAPACITY);
        assert!(!hints.contains(window(0), SIZE, now));
        assert!(hints.contains(window(1), SIZE, now));
        assert!(hints.contains(window(CAPACITY as u64), SIZE, now));
    }
}
