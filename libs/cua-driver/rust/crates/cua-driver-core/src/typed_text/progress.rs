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

/// How much of a [`Delivery::Rewritten`] copy is quoted, and how much of that
/// comes before the first change.
const QUOTED_CHARS: usize = 200;
const QUOTED_LEAD_CHARS: usize = 40;

/// What the read-back said about typed keys.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Delivery {
    /// Whether the field shows the text, and how many characters arrived.
    Counted((bool, Option<usize>)),
    /// The field shows the text with its own quotes or dashes in it, so not
    /// as typed. Holds what it shows instead; of a long text, the part around
    /// the first change.
    Rewritten(String),
}

/// The old value on both sides of the selection that the text replaces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Kept {
    pub head: String,
    pub tail: String,
}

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

/// Whether `after` shows a copy of `text` besides the `copies` in the part of
/// the old value that typing leaves in place. An app that reformats its value
/// can merge copies, so reaching the `full` length counts too.
fn shows_new_copy(
    before: Option<&str>,
    (copies, full): (usize, usize),
    after: &str,
    text: &str,
) -> bool {
    Some(after) != before
        && after.contains(text)
        && (after == text || after.matches(text).count() > copies || after.chars().count() >= full)
}

/// Whether AppKit's smart quotes and dashes can change `text` as it is typed.
pub fn may_be_rewritten(text: &str) -> bool {
    text.contains(['\'', '"']) || text.contains("--")
}

/// What `value` shows between the kept sides, when that is `text` with at
/// least one smart quote or dash and no other difference.
fn rewritten_copy<'a>(kept: &Kept, value: &'a str, text: &str) -> Option<&'a str> {
    let shown = value
        .strip_prefix(kept.head.as_str())?
        .strip_suffix(kept.tail.as_str())?;
    (shown != text && after_rewriting(shown, text) == Some("")).then_some(shown)
}

/// What follows `text` in `shown`, which may have a smart quote for a straight
/// one and an em dash for exactly two hyphens. In a longer run an em dash does
/// not say how many hyphens it stands for, so that run must show as typed.
fn after_rewriting<'a>(mut shown: &'a str, mut text: &str) -> Option<&'a str> {
    while let Some(typed) = text.chars().next() {
        let hyphens = text.len() - text.trim_start_matches('-').len();
        let (unit, smart): (usize, &[char]) = match typed {
            '-' if hyphens == 2 => (hyphens, &['\u{2014}']),
            '-' => (hyphens, &[]),
            '\'' => (
                1,
                &['\u{2018}', '\u{2019}', '\u{201a}', '\u{2039}', '\u{203a}'],
            ),
            '"' => (1, &['\u{201c}', '\u{201d}', '\u{201e}', '\u{ab}', '\u{bb}']),
            _ => (typed.len_utf8(), &[]),
        };
        let (typed, rest) = text.split_at(unit);
        shown = shown
            .strip_prefix(typed)
            .or_else(|| shown.strip_prefix(smart))?;
        text = rest;
    }
    Some(shown)
}

/// At most [`QUOTED_CHARS`] of a rewritten copy, with its first change in them.
fn quoted(shown: &str, text: &str) -> String {
    let same = shown.chars().zip(text.chars()).take_while(|(a, b)| a == b);
    let skipped = match shown.chars().count() {
        0..=QUOTED_CHARS => 0,
        _ => same.count().saturating_sub(QUOTED_LEAD_CHARS),
    };
    shown.chars().skip(skipped).take(QUOTED_CHARS).collect()
}

fn em_dashes(value: &str) -> usize {
    value.matches('\u{2014}').count()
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
/// Give `kept` when typing must change the value, and the field already held
/// the text or the text [`may_be_rewritten`]: only a further copy then proves
/// delivery, and a copy with smart punctuation ends the poll as
/// [`Delivery::Rewritten`]. Without it, any copy of the exact text counts.
pub fn await_typed_delivery(
    before: Option<&str>,
    kept: Option<&Kept>,
    text: &str,
    terminal: bool,
    deadline: Instant,
    read_value: impl FnMut() -> Option<String>,
    is_web: impl FnOnce() -> bool,
) -> Delivery {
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
    kept: Option<&Kept>,
    text: &str,
    terminal: bool,
    deadline: Instant,
    mut read_value: impl FnMut() -> Option<String>,
    is_web: impl FnOnce() -> bool,
    mut now: impl FnMut() -> Instant,
) -> Delivery {
    let terminal_copies =
        terminal.then(|| before.map_or(usize::MAX, |before| before.matches(text).count()));
    // Each poll compares with these instead of searching the old value again.
    let kept_value = kept.map(|Kept { head, tail }| format!("{head}{tail}"));
    let held = kept_value.as_deref().map(|value| {
        let full = value.chars().count() + text.chars().count();
        (value.matches(text).count(), full)
    });
    let held_dashes = text
        .contains("--")
        .then(|| em_dashes(kept_value.as_deref().or(before).unwrap_or_default()));
    // A selection that already showed the text with smart punctuation looks the
    // same whether or not the keys replaced it.
    let looks_typed = kept
        .zip(before)
        .is_some_and(|(kept, before)| rewritten_copy(kept, before, text).is_some());
    let mut best_partial = None;
    let mut last_value = None;
    let mut still_since = now();
    let mut deadline = deadline;
    loop {
        let after = read_value();
        // Checked before the exact text: an older copy of that elsewhere in the
        // field says nothing about this one.
        let rewritten = kept
            .zip(after.as_deref().filter(|after| Some(*after) != before))
            .and_then(|(kept, after)| rewritten_copy(kept, after, text));
        if let Some(shown) = rewritten {
            return Delivery::Rewritten(quoted(shown, text));
        }
        let progress = match held {
            Some(held) => progress_when(before, after.as_deref(), text, |after| {
                shows_new_copy(before, held, after, text)
            }),
            None => typed_progress(before, after.as_deref(), text, terminal_copies),
        };
        if last_value.is_some() && after != last_value {
            still_since = now();
        }
        last_value = after;
        match progress {
            TypedProgress::Complete => {
                return Delivery::Counted((true, Some(text.chars().count())));
            }
            // Growth does not count keys once a dash took the place of several.
            TypedProgress::Partial(_)
                if held_dashes
                    .zip(last_value.as_deref())
                    .is_some_and(|(held, after)| em_dashes(after) > held) =>
            {
                best_partial = None;
            }
            TypedProgress::Partial(delivered) => {
                best_partial =
                    Some(best_partial.map_or(delivered, |best: usize| best.max(delivered)));
            }
            TypedProgress::Unverifiable => return Delivery::Counted((false, None)),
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
            if best_partial == Some(0) && (looks_typed || is_web()) {
                best_partial = None;
            }
            return Delivery::Counted((false, best_partial));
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
        assert_eq!(
            delivery,
            Delivery::Counted((true, Some(text.chars().count())))
        );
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
        assert_eq!(delivery, Delivery::Counted((false, Some(5))));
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
        assert_eq!(outcome, Delivery::Counted((true, Some(2))));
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
        let outcome = counted(await_typed_delivery(
            Some(""),
            None,
            text,
            false,
            Instant::now(),
            || Some("aq".to_owned()),
            || false,
        ));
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
            let outcome = counted(await_typed_delivery(
                Some(before),
                None,
                text,
                true,
                Instant::now(),
                || Some(after.to_owned()),
                || false,
            ));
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
            Delivery::Counted((false, None))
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
            Delivery::Counted((false, Some(6)))
        );
    }

    #[test]
    fn keys_that_never_landed_are_not_confirmed_by_text_already_in_the_field() {
        for (before, kept) in [
            ("say hello", ("say hello", "")),
            ("hello", ("hello", "")),
            // The selected "say" was to be replaced.
            ("say hello", ("", " hello")),
        ] {
            assert_eq!(
                polled(before, kept, &[before], "hello"),
                (Delivery::Counted((false, Some(0))), GIVE_UP_READS),
                "before={before:?} kept={kept:?}"
            );
        }
    }

    #[test]
    fn a_further_copy_of_text_already_in_the_field_is_awaited_and_confirmed() {
        for (before, kept, values) in [
            // The first reads still show the old value or part of the text.
            (
                "hello",
                ("hello", ""),
                &["hello", "hellohe", "hellohello"][..],
            ),
            // At a caret inside the copy that was there.
            ("hello", ("hel", "lo"), &["hello", "helhellolo"]),
            // Over a selection: of the whole value, and of another word.
            ("hello!", ("", ""), &["hello!", "hello"]),
            ("say hello", ("", " hello"), &["say hello", "hello hello"]),
        ] {
            assert_eq!(
                polled(before, kept, values, "hello"),
                (Delivery::Counted((true, Some(5))), values.len() as u32),
                "before={before:?} kept={kept:?}"
            );
        }
    }

    #[test]
    fn a_partial_second_copy_reports_what_arrived() {
        let outcome = await_typed_delivery(
            Some("hello"),
            Some(&kept("hello", "")),
            "hello",
            false,
            Instant::now(),
            || Some("hellohe".to_owned()),
            || false,
        );
        assert_eq!(outcome, Delivery::Counted((false, Some(2))));
    }

    #[test]
    fn smart_punctuation_ends_the_poll_as_rewritten_and_never_as_the_text() {
        for (text, shown) in [
            (
                "Don't forget: the \"Q4\" plan isn't final -- ask Sam.",
                "Don\u{2019}t forget: the \u{201c}Q4\u{201d} plan isn\u{2019}t final \u{2014} ask Sam.",
            ),
            ("x 'y' z", "x \u{2018}y\u{2019} z"),
            ("a -- b", "a \u{2014} b"),
            // Only some of it is rewritten.
            ("x--y 'z'", "x\u{2014}y 'z'"),
            ("a --- b -- c", "a --- b \u{2014} c"),
            // A smart character that was typed shows as itself.
            ("\u{2014} it's", "\u{2014} it\u{2019}s"),
        ] {
            for (selected, head, tail) in [
                ("", "", ""),
                ("", "Hi. ", " Bye."),
                ("a longer selection that typing replaces, so it shrinks", "", "."),
                // Copies that were there already, as typed and rewritten.
                ("", text, ""),
                ("", shown, shown),
            ] {
                let before = [head, selected, tail].concat();
                let after = [head, shown, tail].concat();
                assert_eq!(
                    polled(&before, (head, tail), &[&before, &after], text),
                    (Delivery::Rewritten(shown.to_owned()), 2),
                    "before={before:?} after={after:?}"
                );
            }
        }
    }

    #[test]
    fn a_read_back_that_smart_punctuation_does_not_explain_is_not_confirmed() {
        for (before, sides, after, text, count) in [
            // Three hyphens typed beside a dash, of which only two landed.
            (
                "\u{2014}",
                ("\u{2014}", ""),
                "\u{2014}\u{2014}",
                "---",
                None,
            ),
            (
                "\u{2014}",
                ("", "\u{2014}"),
                "\u{2014}\u{2014}",
                "---",
                None,
            ),
            // The same value for two and for three typed hyphens.
            ("\u{2014}", ("", ""), "a \u{2014} b", "a --- b", None),
            ("", ("", ""), "a \u{2014} b", "a --- b", None),
            ("", ("", ""), "\u{2014}", "---", None),
            ("", ("", ""), "\u{2014}-", "---", None),
            ("", ("", ""), "\u{2014}", "----", None),
            ("", ("", ""), "\u{2014}\u{2014}", "----", None),
            ("", ("", ""), "\u{2014}\u{2014}", "-----", None),
            // Only the start of the text arrived.
            ("", ("", ""), "a \u{2014}", "a -- b", None),
            // One hyphen stays one, and quotes keep their kind.
            ("", ("", ""), "a \u{2014} b", "a - b", Some(5)),
            ("", ("", ""), "\u{201c}a\u{201d}", "'a'", Some(3)),
            (
                "",
                ("", ""),
                "say \u{201c}ho\u{201d}",
                "say \"hi\"",
                Some(8),
            ),
            // A field does not straighten quotes that were typed smart.
            ("", ("", ""), "it's", "it\u{2019}s", Some(4)),
            // Not at the caret, and not with the rest of the value kept.
            ("ab", ("ab", ""), "it\u{2019}sab", "it's", Some(4)),
            ("ab", ("ab", ""), "xbit\u{2019}s", "it's", Some(4)),
        ] {
            let (delivery, _) = polled(before, sides, &[after], text);
            assert_eq!(
                delivery,
                Delivery::Counted((false, count)),
                "before={before:?} after={after:?} text={text:?}"
            );
        }
    }

    #[test]
    fn a_rewritten_copy_that_was_there_before_the_keys_proves_nothing() {
        let shown = "it\u{2019}s";
        assert_eq!(
            polled(shown, (shown, ""), &[shown], "it's"),
            (Delivery::Counted((false, Some(0))), GIVE_UP_READS)
        );
        // Selected, it looks the same with and without the keys.
        assert_eq!(
            polled(shown, ("", ""), &[shown], "it's"),
            (Delivery::Counted((false, None)), GIVE_UP_READS)
        );
    }

    #[test]
    fn a_literal_read_back_of_rewritable_text_is_still_confirmed() {
        for text in ["it's", "a -- b", "---", "git log --oneline"] {
            for (head, tail) in [("", ""), ("x ", " y"), (text, ""), ("\u{2014}", "-")] {
                let before = [head, tail].concat();
                let after = [head, text, tail].concat();
                assert_eq!(
                    polled(&before, (head, tail), &[&before, &after], text),
                    (Delivery::Counted((true, Some(text.chars().count()))), 2),
                    "before={before:?} after={after:?}"
                );
            }
        }
    }

    /// Without the selection nothing says where the text went.
    #[test]
    fn smart_punctuation_without_a_known_selection_is_not_confirmed() {
        assert_eq!(
            reads_until_settled(Some(""), &["it\u{2019}s"], "it's").0,
            (false, Some(4))
        );
        assert_eq!(
            reads_until_settled(Some(""), &["a \u{2014} b"], "a -- b"),
            ((false, None), GIVE_UP_READS)
        );
    }

    #[test]
    fn a_long_rewritten_text_is_quoted_around_its_first_change() {
        let text = format!("{}it's{}", "a".repeat(500), "b".repeat(500));
        let shown = text.replace('\'', "\u{2019}");
        let quote = format!("{}it\u{2019}s{}", "a".repeat(38), "b".repeat(158));
        assert_eq!(
            polled("", ("", ""), &[&shown], &text),
            (Delivery::Rewritten(quote), 1)
        );
    }

    fn kept(head: &str, tail: &str) -> Kept {
        Kept {
            head: head.to_owned(),
            tail: tail.to_owned(),
        }
    }

    fn counted(delivery: Delivery) -> (bool, Option<usize>) {
        match delivery {
            Delivery::Counted(read) => read,
            Delivery::Rewritten(shown) => panic!("rewritten as {shown:?}"),
        }
    }

    fn reads_until_settled(
        before: Option<&str>,
        values: &[&str],
        text: &str,
    ) -> ((bool, Option<usize>), u32) {
        let (delivery, reads) = polled_keeping(before, None, values, text);
        (counted(delivery), reads)
    }

    /// Poll with `text` going between the `(head, tail)` of `before`.
    fn polled(
        before: &str,
        (head, tail): (&str, &str),
        values: &[&str],
        text: &str,
    ) -> (Delivery, u32) {
        polled_keeping(Some(before), Some(&kept(head, tail)), values, text)
    }

    fn polled_keeping(
        before: Option<&str>,
        kept: Option<&Kept>,
        values: &[&str],
        text: &str,
    ) -> (Delivery, u32) {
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
