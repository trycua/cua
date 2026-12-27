// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Waits that end on time. macOS groups ordinary timers to save power, so
//! `thread::sleep(2 ms)` takes 4.5 ms and `sleep(28 ms)` about 38 ms.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};

/// How early the kernel timer ends, so its rounding up cannot overshoot.
const MARGIN: Duration = Duration::from_millis(1);

/// Wait for `gap`, never less: a timer exempt from grouping, then a spin of
/// at most [`MARGIN`].
pub(super) fn wait(gap: Duration) {
    let end = Instant::now() + gap;
    let coarse = gap.saturating_sub(MARGIN);
    if !coarse.is_zero() && !critical_timer(coarse) {
        std::thread::sleep(coarse);
    }
    while Instant::now() < end {
        std::hint::spin_loop();
    }
}

/// Block on a one-shot `NOTE_CRITICAL` timer. Returns whether it was armed.
fn critical_timer(duration: Duration) -> bool {
    // SAFETY: a new descriptor that only this function owns.
    let queue = match unsafe { libc::kqueue() } {
        -1 => return false,
        fd => unsafe { OwnedFd::from_raw_fd(fd) },
    };
    let timer = libc::kevent64_s {
        ident: 1,
        filter: libc::EVFILT_TIMER,
        flags: libc::EV_ADD | libc::EV_ONESHOT,
        fflags: libc::NOTE_NSECONDS | libc::NOTE_CRITICAL,
        data: i64::try_from(duration.as_nanos()).unwrap_or(i64::MAX),
        udata: 0,
        ext: [0, 0],
    };
    let mut fired = timer;
    // SAFETY: both events outlive the call, which reads one and writes one.
    let count = unsafe {
        libc::kevent64(
            queue.as_raw_fd(),
            &timer,
            1,
            &mut fired,
            1,
            0,
            std::ptr::null(),
        )
    };
    count == 1 && fired.flags & libc::EV_ERROR == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wait_never_ends_early() {
        for ms in [0, 1, 2, 12] {
            let gap = Duration::from_millis(ms);
            let started = Instant::now();
            wait(gap);
            assert!(started.elapsed() >= gap, "{gap:?}");
        }
        assert!(critical_timer(Duration::from_millis(1)));
    }
}
