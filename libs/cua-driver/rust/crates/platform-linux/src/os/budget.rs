// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! How long one call may hold its input worker.

use std::time::Duration;

/// Upper bound for one foreground input transaction: focus confirmation plus
/// the injection itself. Typing sleeps per character, so scale with `chars`.
pub(crate) fn foreground_budget(chars: usize) -> Duration {
    Duration::from_millis(12_000 + (chars as u64) * 40)
}

/// The budget of a `type_text` call that types `chars` characters. A
/// compositor's own keyboard may give itself a deadline, which starts once the
/// window is focused and stops the call with how far it got; the call allows
/// that `own` time plus the foreground setup, so that deadline ends it first.
pub(crate) fn typing_budget(chars: usize, own: Option<Duration>) -> Duration {
    let budget = foreground_budget(chars);
    own.map_or(budget, |own| budget.max(foreground_budget(0) + own))
}

/// The budget of a `type_text` call that types `text`, whichever input route it
/// takes. libei text with line breaks takes time between its parts, and X11
/// text with non-ASCII characters settles around remaps and ASCII/non-ASCII
/// boundaries.
pub(crate) fn text_typing_budget(text: &str) -> Duration {
    let extra = if crate::wayland::is_wayland() {
        crate::wayland::text_pacing(text)
    } else {
        crate::x11_text_plan::x11_text_pacing(text)
    };
    let chars = text.chars().count();
    typing_budget(chars, crate::wayland::compositor::typing_budget(chars)) + extra
}

#[cfg(test)]
#[test]
fn niri_typing_outlasts_the_keyboard_deadline() {
    // niri's keyboard allows itself a deadline per key and reports how far
    // it got when that passes. A call budget that ran out first would cut
    // the text off with a bare timeout, and a retry would type its start
    // again.
    for chars in [0, 1, 150, 1_000, 100_000] {
        let own = crate::wayland::niri::keyboard_budget(chars);
        assert!(typing_budget(chars, Some(own)) > own, "{chars} characters");
        assert_eq!(typing_budget(chars, None), foreground_budget(chars));
    }
}

/// The extra time a caller's pause between characters takes.
pub(crate) fn paced(chars: usize, pacing: crate::input::TypePacing) -> Duration {
    Duration::from_millis(pacing.delay_ms.saturating_mul(chars as u64))
}
