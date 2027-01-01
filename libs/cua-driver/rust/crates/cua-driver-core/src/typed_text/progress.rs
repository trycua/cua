// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! How much of a typed text has reached the field, for a target that drains
//! its queue after the keys were posted.

use std::time::{Duration, Instant};

/// A readable field that has not grown and has not moved for this long is not
/// going to (an app ignoring synthesized keys, or web content echoing a stale
/// AXValue). Stop polling instead of burning the whole drain timeout.
const UNCHANGED_GIVE_UP: Duration = Duration::from_millis(500);

pub const DELIVERY_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

pub const DELIVERY_DRAIN_POLL_INTERVAL: Duration = Duration::from_millis(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TypedProgress {
    Complete,
    Partial(usize),
    Unchanged,
    Changed,
    Unverifiable,
}

/// Read-back verification for a keystroke rung: did the typed text actually land?
///
/// `before`/`after` are `AXValue` read from the target field before and after
/// the keystrokes. Only `Complete` positively confirms the text landed:
/// - unreadable `after` (`None`) → `Unverifiable` (Catalyst case; the agent
///   must confirm via screenshot).
/// - `after` contains the complete text → `Complete`; a terminal needs a copy
///   beyond those in `before`.
/// - empty input text → trivially `Complete`.
///
/// Otherwise classify an observable insertion without mistaking a prefix for
/// complete delivery. A positive length delta is an exact delivered-character
/// count for insert-at-cursor typing; it is capped at the request size
/// defensively. Apps that normalize input (smart quotes, autocomplete) may fail
/// the substring/length test even though something landed — we report it as
/// unverified rather than erroring, so the agent can still confirm.
pub fn typed_progress(
    before: Option<&str>,
    after: Option<&str>,
    text: &str,
    terminal_copies: Option<usize>,
) -> TypedProgress {
    progress_when(before, after, text, |after| match terminal_copies {
        Some(copies) => Some(after) != before && after.matches(text).count() > copies,
        None => after.contains(text),
    })
}

/// [`typed_progress`] with the caller's rule for when `after` shows the text.
fn progress_when(
    before: Option<&str>,
    after: Option<&str>,
    text: &str,
    shown: impl FnOnce(&str) -> bool,
) -> TypedProgress {
    if text.is_empty() {
        return TypedProgress::Complete;
    }
    let Some(after) = after else {
        return TypedProgress::Unverifiable;
    };
    if shown(after) {
        return TypedProgress::Complete;
    }
    // Enter, Tab and Return are not characters a field keeps: they submit,
    // move focus, or reset the field (a spreadsheet Name Box jumps and
    // rewrites itself). A read-back after them says nothing about how many
    // characters landed, so a shortfall must not be reported as partial
    // delivery that the caller then retries.
    if text.contains(['\n', '\r', '\t']) {
        return TypedProgress::Unverifiable;
    }
    let Some(before) = before else {
        return TypedProgress::Unverifiable;
    };
    if after == before {
        return TypedProgress::Unchanged;
    }
    match after.chars().count().saturating_sub(before.chars().count()) {
        0 => TypedProgress::Changed,
        delivered => TypedProgress::Partial(delivered.min(text.chars().count())),
    }
}

/// Whether `after` shows a copy of `text` besides those in `kept`, the part of
/// the old value that typing leaves in place. An app that reformats its value
/// can merge copies, so growth by the whole text counts too.
fn shows_new_copy(before: Option<&str>, kept: &str, after: &str, text: &str) -> bool {
    let chars = |value: &str| value.chars().count();
    Some(after) != before
        && after.contains(text)
        && (after == text
            || after.matches(text).count() > kept.matches(text).count()
            || chars(after) >= chars(kept) + chars(text))
}

/// Read-back verification for the `AXSelectedText` write. An insert that must
/// change the value and leaves it exactly as it was inserted nothing, even
/// when the value already contains the text: Chromium contenteditables accept
/// the write without applying it, and a field that already held the piece
/// elsewhere would otherwise read as complete and skip the key rung. A
/// selection replaced by equal text is a legitimate no-op, so it keeps the
/// substring verdict, as does an unreadable selection.
pub fn ax_insert_progress(
    before: Option<&str>,
    after: Option<&str>,
    text: &str,
    changes_value: bool,
) -> TypedProgress {
    if changes_value && !text.is_empty() && before.is_some() && before == after {
        return TypedProgress::Unchanged;
    }
    typed_progress(before, after, text, None)
}

/// Poll the field until it shows the typed text, or `deadline`.
///
/// `kept` is the old value without the selection that the text replaces. Give
/// it when the field already held the text and typing must change the value:
/// only a further copy then proves delivery. Without it, any copy does.
pub fn await_typed_delivery(
    before: Option<&str>,
    kept: Option<&str>,
    text: &str,
    terminal: bool,
    deadline: Instant,
    read_value: impl FnMut() -> Option<String>,
    is_web: impl FnOnce() -> bool,
) -> (bool, Option<usize>) {
    await_typed_delivery_on(
        before,
        kept,
        text,
        terminal,
        deadline,
        read_value,
        is_web,
        Instant::now,
    )
}

#[allow(clippy::too_many_arguments)]
fn await_typed_delivery_on(
    before: Option<&str>,
    kept: Option<&str>,
    text: &str,
    terminal: bool,
    deadline: Instant,
    mut read_value: impl FnMut() -> Option<String>,
    is_web: impl FnOnce() -> bool,
    mut now: impl FnMut() -> Instant,
) -> (bool, Option<usize>) {
    let terminal_copies =
        terminal.then(|| before.map_or(usize::MAX, |before| before.matches(text).count()));
    let mut best_partial = None;
    let mut last_value = None;
    let mut still_since = now();
    let mut deadline = deadline;
    loop {
        let after = read_value();
        let progress = match kept {
            Some(kept) => progress_when(before, after.as_deref(), text, |after| {
                shows_new_copy(before, kept, after, text)
            }),
            None => typed_progress(before, after.as_deref(), text, terminal_copies),
        };
        if last_value.is_some() && after != last_value {
            still_since = now();
        }
        last_value = after;
        match progress {
            TypedProgress::Complete => return (true, Some(text.chars().count())),
            TypedProgress::Partial(delivered) => {
                best_partial =
                    Some(best_partial.map_or(delivered, |best: usize| best.max(delivered)));
            }
            TypedProgress::Unverifiable => return (false, None),
            TypedProgress::Changed => best_partial = None,
            TypedProgress::Unchanged => {
                // A stale read can echo the original value after a prefix.
                // Keep waiting for the rest of the text in that case.
                best_partial.get_or_insert(0);
            }
        }
        if best_partial.unwrap_or(0) == 0 && now().duration_since(still_since) >= UNCHANGED_GIVE_UP
        {
            deadline = now();
        }
        if now() >= deadline {
            if best_partial == Some(0) && is_web() {
                best_partial = None;
            }
            return (false, best_partial);
        }
        std::thread::sleep(DELIVERY_DRAIN_POLL_INTERVAL);
    }
}

pub fn reported_delivery(
    outcome: (bool, Option<usize>),
    is_terminal_target: bool,
) -> (bool, Option<usize>) {
    let (verified, delivered) = outcome;
    (
        verified,
        delivered.filter(|_| verified || !is_terminal_target),
    )
}

/// Where a batched send resumes in a native field; web content and terminals are never retyped.
pub fn retype_from(
    outcome: (bool, Option<usize>),
    total: usize,
    is_terminal_target: bool,
    is_web: impl FnOnce() -> bool,
) -> Option<usize> {
    let (false, Some(done)) = outcome else {
        return None;
    };
    (done > 0 && done < total && !is_terminal_target && !is_web()).then_some(done)
}

pub fn appends_prefix(before: Option<&str>, after: Option<&str>, text: &str, done: usize) -> bool {
    let (Some(before), Some(after)) = (before, after) else {
        return false;
    };
    after
        .strip_prefix(before)
        .is_some_and(|added| added.chars().eq(text.chars().take(done)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLOCK_STEP: Duration = Duration::from_millis(100);

    const GIVE_UP_READS: u32 = (UNCHANGED_GIVE_UP.as_millis() / CLOCK_STEP.as_millis()) as u32;

    #[test]
    fn typed_progress_classifies_readback() {
        use TypedProgress::*;
        for (before, after, text, expected) in [
            // Catalyst: can't read AXValue back, so delivery cannot be confirmed.
            (None, None, "hi", Unverifiable),
            (Some(""), None, "hi", Unverifiable),
            (None, Some("h"), "hi", Unverifiable),
            (Some(""), Some("hi"), "hi", Complete),
            (Some("ab"), Some("ab hi"), "hi", Complete),
            // An observable prefix is partial delivery, never completion.
            (
                Some(""),
                Some("BEGINpayload"),
                "BEGINpayloadEND",
                Partial(12),
            ),
            (Some("ab"), Some("ab"), "hi", Unchanged),
            (None, None, "", Complete),
            // A submitted field rewrites itself; the shortfall proves nothing.
            (Some("A1"), Some("A1xx"), "$Controls.A1\n", Unverifiable),
            (Some(""), Some("one\ntwo"), "one\ntwo", Complete),
        ] {
            assert_eq!(
                typed_progress(before, after, text, None),
                expected,
                "before={before:?} after={after:?} text={text:?}"
            );
        }
    }

    #[test]
    fn ax_insert_that_leaves_the_value_unchanged_did_not_land() {
        use TypedProgress::*;
        for (before, after, text, selection_was_empty, expected) in [
            // The field already held the piece elsewhere and the write applied
            // nothing (a Chromium contenteditable): not complete.
            (Some("lorem en"), Some("lorem en"), "en", true, Unchanged),
            // A selection replaced by equal text is a legitimate no-op.
            (Some("hi"), Some("hi"), "hi", false, Complete),
            // An insert that landed is still complete.
            (Some("ab en"), Some("ab en en"), "en", true, Complete),
            (Some(""), Some("hi"), "hi", true, Complete),
            // Without a readable before value the substring verdict stands.
            (None, Some("ab en"), "en", true, Complete),
            (Some("ab"), None, "en", true, Unverifiable),
        ] {
            assert_eq!(
                ax_insert_progress(before, after, text, selection_was_empty),
                expected,
                "before={before:?} after={after:?} text={text:?} \
                 selection_was_empty={selection_was_empty}"
            );
        }
    }

    #[test]
    fn delivery_waits_through_a_partial_readback_until_complete() {
        let text = "BEGIN-payload-END";
        let mut values = std::collections::VecDeque::from([
            Some("BEGIN-payload".to_owned()),
            Some(text.to_owned()),
        ]);
        let mut reads = 0;
        let delivery = await_typed_delivery(
            Some(""),
            None,
            text,
            false,
            Instant::now() + Duration::from_secs(1),
            || {
                reads += 1;
                values.pop_front().flatten()
            },
            || false,
        );
        assert_eq!(delivery, (true, Some(text.chars().count())));
        assert_eq!(reads, 2, "completion must wait past the prefix readback");
    }

    #[test]
    fn drained_prefix_reports_the_delivered_character_count() {
        let delivery = await_typed_delivery(
            Some(""),
            None,
            "BEGIN-payload-END",
            false,
            Instant::now(),
            || Some("BEGIN".to_owned()),
            || false,
        );
        assert_eq!(delivery, (false, Some(5)));
    }

    #[test]
    fn zero_progress_stops_polling_after_the_give_up_window() {
        assert_eq!(
            reads_until_settled(Some("abc"), &["abc"], "xyz"),
            ((false, Some(0)), GIVE_UP_READS)
        );
    }

    #[test]
    fn a_stale_value_after_a_prefix_does_not_end_the_drain_early() {
        let mut values = vec!["a"];
        values.extend(std::iter::repeat_n("", GIVE_UP_READS as usize + 1));
        values.push("abc");
        assert_eq!(
            reads_until_settled(Some(""), &values, "abc"),
            ((true, Some(3)), values.len() as u32)
        );
    }

    #[test]
    fn a_changed_read_back_that_did_not_grow_is_not_a_zero_delivery() {
        let text = "abcdefghijklmnopq";
        assert_eq!(
            typed_progress(Some("xx"), Some("aq"), text, None),
            TypedProgress::Changed
        );
        assert_eq!(
            typed_progress(Some("xxx"), Some("a"), text, None),
            TypedProgress::Changed
        );
        assert_eq!(
            typed_progress(
                Some("say hello world"),
                Some("say \u{201c}hi\u{201d}"),
                "\"hi\"",
                None
            ),
            TypedProgress::Changed
        );
        assert_eq!(
            typed_progress(Some("$ "), Some("$ "), text, None),
            TypedProgress::Unchanged
        );
        assert_eq!(
            typed_progress(Some(""), Some("ab"), text, None),
            TypedProgress::Partial(2)
        );
    }

    #[test]
    fn a_shrinking_read_back_keeps_polling_until_the_text_shows() {
        let mut values = std::collections::VecDeque::from(["h", "hi"]);
        let mut reads = 0;
        let outcome = await_typed_delivery(
            Some("xx"),
            None,
            "hi",
            false,
            Instant::now() + Duration::from_secs(1),
            || {
                reads += 1;
                values.pop_front().map(str::to_owned)
            },
            || false,
        );
        assert_eq!(outcome, (true, Some(2)));
        assert_eq!(reads, 2);
    }

    #[test]
    fn a_still_changed_read_back_stops_polling_after_the_give_up_window() {
        assert_eq!(
            reads_until_settled(Some("xx"), &["aq"], "abcdefghijklmnopq"),
            ((false, None), GIVE_UP_READS)
        );
    }

    #[test]
    fn a_moving_changed_read_back_keeps_polling_until_the_text_shows() {
        let values = ["d", "dr", "dra", "draf", "draft", "draft ", "final"];
        assert!(values.len() as u32 > GIVE_UP_READS);
        assert_eq!(
            reads_until_settled(Some("draft one"), &values, "final"),
            ((true, Some(5)), values.len() as u32)
        );
    }

    #[test]
    fn a_native_field_retypes_only_a_proven_partial_tail() {
        assert_eq!(retype_from((false, Some(1)), 5, false, || false), Some(1));
        assert_eq!(retype_from((false, Some(4)), 5, false, || false), Some(4));
        assert_eq!(retype_from((false, Some(4)), 5, false, || true), None);
        assert_eq!(retype_from((false, Some(4)), 5, true, || false), None);
        assert_eq!(retype_from((false, Some(5)), 5, false, || false), None);
        assert_eq!(retype_from((true, Some(5)), 5, false, || false), None);
        assert_eq!(retype_from((false, None), 5, false, || false), None);
        assert_eq!(retype_from((false, Some(0)), 5, false, || false), None);
        assert!(appends_prefix(Some("ab"), Some("ab"), "cde", 0));
        assert!(!appends_prefix(Some("ab"), Some("aX"), "cde", 0));
    }

    #[test]
    fn an_unconfirmed_terminal_insert_reports_no_delivered_count() {
        assert_eq!(reported_delivery((false, Some(0)), true), (false, None));
        assert_eq!(reported_delivery((false, Some(3)), true), (false, None));
        assert_eq!(reported_delivery((true, Some(5)), true), (true, Some(5)));
        assert_eq!(reported_delivery((false, Some(3)), false), (false, Some(3)));
        assert_eq!(reported_delivery((false, None), false), (false, None));
    }

    #[test]
    fn a_first_character_per_event_read_back_is_not_retyped() {
        let text = "abcdefghijklmnopq";
        let outcome = await_typed_delivery(
            Some(""),
            None,
            text,
            false,
            Instant::now(),
            || Some("aq".to_owned()),
            || false,
        );
        assert_eq!(outcome, (false, Some(2)));
        assert_eq!(
            retype_from(outcome, text.chars().count(), false, || false),
            Some(2)
        );
        assert!(!appends_prefix(Some(""), Some("aq"), text, 2));
    }

    #[test]
    fn a_partial_is_retyped_only_after_its_typed_prefix() {
        for (before, after, done, appended) in [
            (Some(""), Some("ab"), 2, true),
            (Some("x"), Some("xab"), 2, true),
            (Some("x"), Some("xé"), 1, false),
            (Some("x"), Some("abx"), 2, false),
            (Some(""), Some("ba"), 2, false),
            (Some("x"), Some("yab"), 2, false),
            (Some(""), Some("abc"), 2, false),
            (None, Some("ab"), 2, false),
            (Some(""), None, 2, false),
        ] {
            assert_eq!(
                appends_prefix(before, after, "abcdef", done),
                appended,
                "before={before:?} after={after:?} done={done}"
            );
        }
        assert!(appends_prefix(Some("x"), Some("xé"), "éabc", 1));
    }

    #[test]
    fn a_terminal_screen_is_never_retyped() {
        for (before, after, text) in [
            ("$ read -s pw", "$ read -s pw", "secret"),
            ("one\ntwo\n$ vim", "one\n$ vim", "dd"),
            ("$ ", "$ \nfile-a  file-b", "a long command line"),
        ] {
            let outcome = await_typed_delivery(
                Some(before),
                None,
                text,
                true,
                Instant::now(),
                || Some(after.to_owned()),
                || false,
            );
            assert_eq!(
                retype_from(outcome, text.chars().count(), true, || false),
                None,
                "before={before:?} after={after:?} text={text:?}"
            );
        }
    }

    #[test]
    fn a_terminal_confirms_only_a_copy_its_scrollback_did_not_already_hold() {
        use TypedProgress::*;
        let ran = "$ git push\nok\n$ ";
        for (before, after, terminal, expected) in [
            (ran, "$ git push\nok\n$ git pu", true, Partial(6)),
            ("$ ", "$ git push", true, Complete),
            (ran, "$ git push\nok\n$ git push", true, Complete),
            ("$ git push\nok\n$ clear", "$ git push", true, Changed),
            (ran, ran, true, Unchanged),
            ("git push", "git push", false, Complete),
            (ran, "$ git push\nok\n$ git pu", false, Complete),
        ] {
            assert_eq!(
                typed_progress(
                    Some(before),
                    Some(after),
                    "git push",
                    terminal.then(|| before.matches("git push").count()),
                ),
                expected,
                "before={before:?} after={after:?} terminal={terminal}"
            );
        }
        assert_eq!(
            await_typed_delivery(
                None,
                None,
                "git push",
                true,
                Instant::now(),
                || Some("$ git push".to_owned()),
                || false,
            ),
            (false, None)
        );
        assert_eq!(
            await_typed_delivery(
                Some(ran),
                None,
                "git push",
                true,
                Instant::now(),
                || Some("$ git push\nok\n$ git pu".to_owned()),
                || false,
            ),
            (false, Some(6))
        );
    }

    #[test]
    fn keys_that_never_landed_are_not_confirmed_by_text_already_in_the_field() {
        for (before, kept) in [
            ("say hello", "say hello"),
            ("hello", "hello"),
            // The selected "say" was to be replaced.
            ("say hello", " hello"),
        ] {
            assert_eq!(
                reads_until_settled_keeping(Some(before), Some(kept), &[before], "hello"),
                ((false, Some(0)), GIVE_UP_READS),
                "before={before:?} kept={kept:?}"
            );
        }
    }

    #[test]
    fn a_further_copy_of_text_already_in_the_field_is_awaited_and_confirmed() {
        for (before, kept, values) in [
            // The first reads still show the old value or part of the text.
            ("hello", "hello", &["hello", "hellohe", "hellohello"][..]),
            // At a caret inside the copy that was there.
            ("hello", "hello", &["hello", "helhellolo"]),
            // Over a selection: of the whole value, and of another word.
            ("hello!", "", &["hello!", "hello"]),
            ("say hello", " hello", &["say hello", "hello hello"]),
        ] {
            assert_eq!(
                reads_until_settled_keeping(Some(before), Some(kept), values, "hello"),
                ((true, Some(5)), values.len() as u32),
                "before={before:?} kept={kept:?}"
            );
        }
    }

    #[test]
    fn a_partial_second_copy_reports_what_arrived() {
        let outcome = await_typed_delivery(
            Some("hello"),
            Some("hello"),
            "hello",
            false,
            Instant::now(),
            || Some("hellohe".to_owned()),
            || false,
        );
        assert_eq!(outcome, (false, Some(2)));
    }

    fn reads_until_settled(
        before: Option<&str>,
        values: &[&str],
        text: &str,
    ) -> ((bool, Option<usize>), u32) {
        reads_until_settled_keeping(before, None, values, text)
    }

    fn reads_until_settled_keeping(
        before: Option<&str>,
        kept: Option<&str>,
        values: &[&str],
        text: &str,
    ) -> ((bool, Option<usize>), u32) {
        let start = Instant::now();
        let reads = std::cell::Cell::new(0);
        let outcome = await_typed_delivery_on(
            before,
            kept,
            text,
            false,
            start + DELIVERY_DRAIN_TIMEOUT,
            || {
                let index = (reads.get() as usize).min(values.len() - 1);
                reads.set(reads.get() + 1);
                Some(values[index].to_owned())
            },
            || false,
            || start + CLOCK_STEP * reads.get(),
        );
        (outcome, reads.get())
    }
}
