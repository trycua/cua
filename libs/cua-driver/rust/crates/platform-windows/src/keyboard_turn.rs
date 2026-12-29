// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Pure sequencing, partial-insert cleanup, and drain-before-detach rules for
//! Windows `SendInput` keyboard turns. Lives outside the Windows-only `input`
//! module so its unit tests run on every host.

use cua_driver_core::os::Refusal;

/// What became of the input of one turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Sent {
    Nothing,
    /// The target's thread read every event, or had time to.
    Read,
    /// Events may still be unread, and whichever window is foreground when
    /// they are read gets them (#4477). A late keystroke in the user's window
    /// can't be undone; a target left in front costs one click. The rule is
    /// modelled in
    /// `.cursor/skills/formally-verify-cua-driver/models/windows_typing.tla`.
    Unread,
    /// Another window took the foreground between text units.
    Lost,
}

impl Sent {
    /// Why the front may not go back to the previous window.
    pub(crate) fn keeps_front(self) -> Option<&'static str> {
        match self {
            Self::Nothing | Self::Read => None,
            Self::Unread => Some("the target may still read the input that was sent"),
            Self::Lost => Some("another window took the foreground during the call"),
        }
    }
}

/// Complete an attached foreground input turn after its body finishes.
///
/// Detaching the shared input queue (`AttachThreadInput(..., false)`) resets
/// the synchronous keyboard state table. Even when `foreground_mode` is true
/// (no focus handback is pending), any successfully inserted unread input must
/// drain before `queue` is dropped; otherwise an unread chord loses its
/// modifiers (for example, Ctrl+A arriving as plain `a`, #10691).
pub(crate) fn finish_turn<Q>(
    queue: Option<Q>,
    mut sent: Sent,
    mut result: anyhow::Result<()>,
    foreground_mode: bool,
    drain: impl FnOnce(Option<&Q>) -> Result<(), Refusal>,
    stay: impl FnOnce(&'static str),
) -> Result<(), Refusal> {
    if result.is_ok() && sent == Sent::Unread {
        match drain(queue.as_ref()) {
            Ok(()) => sent = Sent::Read,
            Err(refusal) => result = Err(refusal.into()),
        }
    }
    drop(queue);
    if foreground_mode {
        // No pending handback can redirect a queued event.
        return Ok(result?);
    }
    let Some(why) = sent.keeps_front() else {
        return Ok(result?);
    };
    stay(why);
    result.map_err(|error| Refusal::from(error).beside(format!("the target stays in front: {why}")))
}

/// Build a symmetric chord sequence: every modifier down in order, `key` down,
/// `key` up, then every modifier up in reverse (LIFO) order.
///
/// Sending the whole chord in one `SendInput` call preserves Windows' guarantee
/// that no other keyboard event interleaves between modifier press, key press,
/// and modifier release.
pub(crate) fn build_chord<K: Copy, T>(
    modifiers: &[K],
    key: K,
    mut event: impl FnMut(K, bool) -> T,
) -> Vec<T> {
    let mut events = Vec::with_capacity(modifiers.len() * 2 + 2);
    for &modifier in modifiers {
        events.push(event(modifier, false));
    }
    events.push(event(key, false));
    events.push(event(key, true));
    for &modifier in modifiers.iter().rev() {
        events.push(event(modifier, true));
    }
    events
}

/// Start index of the unreleased tail inside a symmetric key sequence (`n`
/// downs followed by `n` matching ups in reverse order) when only the first
/// `inserted` events were accepted.
///
/// Returns `total` (empty tail) when nothing was inserted (`0`) or when the
/// entire sequence was inserted (`total`).
pub(crate) fn chord_release_tail_start(total: usize, inserted: usize) -> usize {
    debug_assert_eq!(total % 2, 0);
    let inserted = inserted.min(total);
    inserted.max(total - inserted)
}

/// Insert a symmetric key sequence (`n` downs followed by `n` matching ups in
/// reverse order). When `send` accepts only a prefix, issue a best-effort
/// release for every key left down (retrying any remaining suffix once) so a
/// partial `SendInput` cannot strand modifiers down.
///
/// Returns `Err(inserted)` with the original short count on any partial or
/// zero insert so callers keep reporting the partial send.
pub(crate) fn insert_symmetric<T>(
    events: &[T],
    mut send: impl FnMut(&[T]) -> usize,
) -> Result<(), usize> {
    let inserted = send(events).min(events.len());
    if inserted == events.len() {
        return Ok(());
    }
    release_pending(
        &events[chord_release_tail_start(events.len(), inserted)..],
        send,
    );
    Err(inserted)
}

/// Retry only the unaccepted suffix once. Callers supply releases only.
pub(crate) fn release_pending<T>(pending: &[T], mut send: impl FnMut(&[T]) -> usize) -> bool {
    if pending.is_empty() {
        return true;
    }
    let released = send(pending).min(pending.len());
    let remaining = &pending[released..];
    remaining.is_empty() || send(remaining) == remaining.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::rc::Rc;

    struct QueueGuard(Rc<RefCell<Vec<&'static str>>>);

    impl Drop for QueueGuard {
        fn drop(&mut self) {
            self.0.borrow_mut().push("detach");
        }
    }

    #[test]
    fn the_front_goes_back_only_when_no_unread_input_can_follow_it() {
        for (sent, stays) in [
            (Sent::Nothing, false),
            (Sent::Read, false),
            (Sent::Unread, true),
            (Sent::Lost, true),
        ] {
            assert_eq!(sent.keeps_front().is_some(), stays, "{sent:?}");
        }
    }

    #[test]
    fn foreground_mode_drains_unread_input_before_detaching() {
        let trace = Rc::new(RefCell::new(Vec::new()));
        let guard = Some(QueueGuard(Rc::clone(&trace)));

        let res = finish_turn(
            guard,
            Sent::Unread,
            Ok(()),
            true,
            |attached| {
                assert!(attached.is_some());
                trace.borrow_mut().push("drain");
                Ok(())
            },
            |_| trace.borrow_mut().push("stay"),
        );

        assert!(res.is_ok());
        assert_eq!(*trace.borrow(), vec!["drain", "detach"]);
    }

    #[test]
    fn foreground_mode_settles_unattached_unread_input() {
        let mut drained_none = false;
        let mut stayed = false;

        let res = finish_turn::<()>(
            None,
            Sent::Unread,
            Ok(()),
            true,
            |attached| {
                assert!(attached.is_none());
                drained_none = true;
                Ok(())
            },
            |_| stayed = true,
        );

        assert!(res.is_ok());
        assert!(drained_none);
        assert!(!stayed);
    }

    #[test]
    fn foreground_mode_stall_detaches_after_drain_without_staying() {
        let trace = Rc::new(RefCell::new(Vec::new()));
        let guard = Some(QueueGuard(Rc::clone(&trace)));

        let err = finish_turn(
            guard,
            Sent::Unread,
            Ok(()),
            true,
            |_| {
                trace.borrow_mut().push("drain");
                Err(Refusal::uncertain("stalled"))
            },
            |_| trace.borrow_mut().push("stay"),
        )
        .unwrap_err();

        assert_eq!(*trace.borrow(), vec!["drain", "detach"]);
        assert_eq!(err.fault().and_then(|f| f.caution.as_deref()), None);
    }

    #[test]
    fn foreground_mode_skips_drain_when_already_read_nothing_or_failed() {
        for (sent, result) in [
            (Sent::Read, Ok(())),
            (Sent::Nothing, Ok(())),
            (Sent::Unread, Err(anyhow::anyhow!("short send"))),
            (Sent::Lost, Err(anyhow::anyhow!("lost foreground"))),
        ] {
            let trace = Rc::new(RefCell::new(Vec::new()));
            let guard = Some(QueueGuard(Rc::clone(&trace)));
            let expected_ok = result.is_ok();

            let res = finish_turn(
                guard,
                sent,
                result,
                true,
                |_| {
                    trace.borrow_mut().push("drain");
                    Ok(())
                },
                |_| trace.borrow_mut().push("stay"),
            );

            assert_eq!(res.is_ok(), expected_ok, "{sent:?}");
            assert_eq!(*trace.borrow(), vec!["detach"], "{sent:?}");
        }
    }

    #[test]
    fn background_mode_drains_and_keeps_front_only_on_undrained_or_lost_exit() {
        let trace = Rc::new(RefCell::new(Vec::new()));
        let ok = finish_turn(
            Some(QueueGuard(Rc::clone(&trace))),
            Sent::Unread,
            Ok(()),
            false,
            |_| {
                trace.borrow_mut().push("drain");
                Ok(())
            },
            |_| trace.borrow_mut().push("stay"),
        );
        assert!(ok.is_ok());
        assert_eq!(*trace.borrow(), vec!["drain", "detach"]);

        let trace = Rc::new(RefCell::new(Vec::new()));
        let stalled = finish_turn(
            Some(QueueGuard(Rc::clone(&trace))),
            Sent::Unread,
            Ok(()),
            false,
            |_| {
                trace.borrow_mut().push("drain");
                Err(Refusal::uncertain("stalled"))
            },
            |_| trace.borrow_mut().push("stay"),
        )
        .unwrap_err();
        assert_eq!(*trace.borrow(), vec!["drain", "detach", "stay"]);
        assert!(stalled
            .fault()
            .and_then(|f| f.caution.as_deref())
            .is_some_and(|c| c.contains("the target stays in front")));

        let trace = Rc::new(RefCell::new(Vec::new()));
        let lost = finish_turn(
            Some(QueueGuard(Rc::clone(&trace))),
            Sent::Lost,
            Err(anyhow::anyhow!("lost")),
            false,
            |_| {
                trace.borrow_mut().push("drain");
                Ok(())
            },
            |_| trace.borrow_mut().push("stay"),
        )
        .unwrap_err();
        assert_eq!(*trace.borrow(), vec!["detach", "stay"]);
        assert!(lost
            .fault()
            .and_then(|f| f.caution.as_deref())
            .is_some_and(|c| c.contains("the target stays in front")));
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Edge {
        Down(&'static str),
        Up(&'static str),
    }

    fn edge(key: &'static str, up: bool) -> Edge {
        if up {
            Edge::Up(key)
        } else {
            Edge::Down(key)
        }
    }

    #[test]
    fn build_chord_orders_plain_single_and_multi_modifier_chords() {
        use Edge::{Down, Up};

        assert_eq!(build_chord(&[], "a", edge), vec![Down("a"), Up("a")]);
        assert_eq!(
            build_chord(&["ctrl"], "a", edge),
            vec![Down("ctrl"), Down("a"), Up("a"), Up("ctrl")]
        );
        assert_eq!(
            build_chord(&["ctrl", "shift"], "z", edge),
            vec![
                Down("ctrl"),
                Down("shift"),
                Down("z"),
                Up("z"),
                Up("shift"),
                Up("ctrl"),
            ]
        );
        assert_eq!(
            build_chord(&["ctrl", "alt", "shift"], "delete", edge),
            vec![
                Down("ctrl"),
                Down("alt"),
                Down("shift"),
                Down("delete"),
                Up("delete"),
                Up("shift"),
                Up("alt"),
                Up("ctrl"),
            ]
        );
    }

    #[test]
    fn insert_symmetric_sends_full_chord_in_one_batch_and_skips_release_on_zero() {
        let chord = build_chord(&["ctrl"], "a", edge);

        let mut calls = Vec::new();
        assert_eq!(
            insert_symmetric(&chord, |batch| {
                calls.push(batch.to_vec());
                batch.len()
            }),
            Ok(())
        );
        assert_eq!(calls, vec![chord.clone()]);

        let mut calls = Vec::new();
        assert_eq!(
            insert_symmetric(&chord, |batch| {
                calls.push(batch.to_vec());
                0
            }),
            Err(0)
        );
        assert_eq!(calls, vec![chord]);
    }

    #[test]
    fn insert_symmetric_releases_only_unreleased_keys_in_lifo_order() {
        use Edge::{Down, Up};

        let cases: &[(&[Edge], usize, &[Edge])] = &[
            // Plain key: [a down, a up]
            (&[Down("a"), Up("a")], 1, &[Up("a")]),
            // Ctrl+A: [ctrl down, a down, a up, ctrl up]
            (
                &[Down("ctrl"), Down("a"), Up("a"), Up("ctrl")],
                1,
                &[Up("ctrl")],
            ),
            (
                &[Down("ctrl"), Down("a"), Up("a"), Up("ctrl")],
                2,
                &[Up("a"), Up("ctrl")],
            ),
            (
                &[Down("ctrl"), Down("a"), Up("a"), Up("ctrl")],
                3,
                &[Up("ctrl")],
            ),
            // Ctrl+Shift+Z
            (
                &[
                    Down("ctrl"),
                    Down("shift"),
                    Down("z"),
                    Up("z"),
                    Up("shift"),
                    Up("ctrl"),
                ],
                1,
                &[Up("ctrl")],
            ),
            (
                &[
                    Down("ctrl"),
                    Down("shift"),
                    Down("z"),
                    Up("z"),
                    Up("shift"),
                    Up("ctrl"),
                ],
                2,
                &[Up("shift"), Up("ctrl")],
            ),
            (
                &[
                    Down("ctrl"),
                    Down("shift"),
                    Down("z"),
                    Up("z"),
                    Up("shift"),
                    Up("ctrl"),
                ],
                3,
                &[Up("z"), Up("shift"), Up("ctrl")],
            ),
            (
                &[
                    Down("ctrl"),
                    Down("shift"),
                    Down("z"),
                    Up("z"),
                    Up("shift"),
                    Up("ctrl"),
                ],
                4,
                &[Up("shift"), Up("ctrl")],
            ),
            (
                &[
                    Down("ctrl"),
                    Down("shift"),
                    Down("z"),
                    Up("z"),
                    Up("shift"),
                    Up("ctrl"),
                ],
                5,
                &[Up("ctrl")],
            ),
        ];

        for &(chord, cut, expected_release) in cases {
            let mut responses = VecDeque::from([cut, expected_release.len()]);
            let mut calls = Vec::new();
            let res = insert_symmetric(chord, |batch| {
                calls.push(batch.to_vec());
                responses.pop_front().unwrap()
            });
            assert_eq!(res, Err(cut), "cut={cut}");
            assert_eq!(calls.len(), 2, "cut={cut}");
            assert_eq!(calls[1].as_slice(), expected_release, "cut={cut}");
        }
    }

    #[test]
    fn insert_symmetric_retries_only_remaining_release_suffix_once() {
        use Edge::Up;

        let chord = build_chord(&["ctrl", "shift"], "z", edge);

        // Initial call inserts Ctrl+Shift down (2); first release sends only Shift up (1);
        // retry sends only Ctrl up.
        let mut responses = VecDeque::from([2usize, 1, 1]);
        let mut calls = Vec::new();
        assert_eq!(
            insert_symmetric(&chord, |batch| {
                calls.push(batch.to_vec());
                responses.pop_front().unwrap()
            }),
            Err(2)
        );
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[1], vec![Up("shift"), Up("ctrl")]);
        assert_eq!(calls[2], vec![Up("ctrl")]);

        // Release retry is bounded to one retry when SendInput stays blocked.
        let mut calls = Vec::new();
        let mut responses = VecDeque::from([1usize, 0, 0]);
        assert_eq!(
            insert_symmetric(&chord, |batch| {
                calls.push(batch.to_vec());
                responses.pop_front().unwrap()
            }),
            Err(1)
        );
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[1], vec![Up("ctrl")]);
        assert_eq!(calls[2], vec![Up("ctrl")]);
    }
}
