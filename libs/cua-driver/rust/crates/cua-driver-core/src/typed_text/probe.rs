// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Typing into a readable field with one round trip to prove that keys arrive
//! and one to prove that the whole text did.

/// Why [`probe_and_burst`] did not confirm the text.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ProbeBurstError<E> {
    /// The target did not take keys before the first one; nothing was sent.
    NotReady,
    /// The first character was sent and never showed.
    FirstKeyUnlanded,
    /// The first character showed, then the target stopped taking keys, as a
    /// one-character field that advances to the next one does. The rest was
    /// not sent.
    LostAfterFirst,
    /// Everything was sent, and the target never showed the whole text.
    BurstUnconfirmed,
    /// `send` failed.
    Send(E),
}

/// Type `text` as its first character, which proves that keys reach the
/// target, and then all the rest at once.
///
/// `can_send` tells whether the target takes keys now and is asked before each
/// of the two sends. `send` posts keys. `confirm` waits, for as long as the
/// caller allows, until everything typed so far (its argument) shows. The
/// target must not already read as the first character, or a key that never
/// landed would pass as confirmed. An empty `text` calls nothing.
///
/// Nothing is checked while the rest goes out: a target that moves the focus
/// after its second character or later is reported as
/// [`ProbeBurstError::BurstUnconfirmed`], and another control may have taken
/// the end of the text.
pub(crate) fn probe_and_burst<E>(
    text: &str,
    mut can_send: impl FnMut() -> bool,
    mut send: impl FnMut(&str) -> Result<(), E>,
    mut confirm: impl FnMut(&str) -> bool,
) -> Result<(), ProbeBurstError<E>> {
    let Some(first) = text.chars().next() else {
        return Ok(());
    };
    let (first, rest) = text.split_at(first.len_utf8());
    if !can_send() {
        return Err(ProbeBurstError::NotReady);
    }
    send(first).map_err(ProbeBurstError::Send)?;
    if !confirm(first) {
        return Err(ProbeBurstError::FirstKeyUnlanded);
    }
    if rest.is_empty() {
        return Ok(());
    }
    if !can_send() {
        return Err(ProbeBurstError::LostAfterFirst);
    }
    send(rest).map_err(ProbeBurstError::Send)?;
    if !confirm(text) {
        return Err(ProbeBurstError::BurstUnconfirmed);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// Runs against a target that answers `ready` and `shown` in turn, and
    /// returns the outcome with every call made, in order. A call beyond the
    /// scripted answers panics.
    fn run(
        text: &str,
        ready: &[bool],
        shown: &[bool],
        fail_send: Option<&str>,
    ) -> (Result<(), ProbeBurstError<String>>, Vec<String>) {
        let calls = RefCell::new(Vec::new());
        let (mut ready, mut shown) = (ready.iter(), shown.iter());
        let outcome = probe_and_burst(
            text,
            || {
                calls.borrow_mut().push("ready".to_owned());
                *ready.next().expect("an unscripted readiness check")
            },
            |keys| {
                calls.borrow_mut().push(format!("send {keys}"));
                if fail_send == Some(keys) {
                    return Err(format!("cannot post {keys}"));
                }
                Ok(())
            },
            |typed| {
                calls.borrow_mut().push(format!("confirm {typed}"));
                *shown.next().expect("an unscripted confirmation")
            },
        );
        assert!(ready.next().is_none(), "a scripted check was not made");
        assert!(shown.next().is_none(), "a scripted confirmation was unused");
        (outcome, calls.into_inner())
    }

    #[test]
    fn an_empty_text_touches_nothing() {
        assert_eq!(run("", &[], &[], None), (Ok(()), vec![]));
    }

    #[test]
    fn one_character_is_the_whole_text() {
        let (outcome, calls) = run("7", &[true], &[true], None);
        assert_eq!(outcome, Ok(()));
        assert_eq!(calls, ["ready", "send 7", "confirm 7"]);
    }

    #[test]
    fn twenty_characters_take_two_sends_and_two_confirmations() {
        let text = "abcdefghijklmnopqrst";
        assert_eq!(text.chars().count(), 20);
        let (outcome, calls) = run(text, &[true, true], &[true, true], None);
        assert_eq!(outcome, Ok(()));
        assert_eq!(
            calls,
            [
                "ready",
                "send a",
                "confirm a",
                "ready",
                "send bcdefghijklmnopqrst",
                "confirm abcdefghijklmnopqrst",
            ]
        );
    }

    #[test]
    fn a_multi_byte_first_character_is_not_split() {
        for (text, first, rest) in [("éa", "é", "a"), ("日本", "日", "本"), ("😀b", "😀", "b")]
        {
            let (outcome, calls) = run(text, &[true, true], &[true, true], None);
            assert_eq!(outcome, Ok(()));
            assert_eq!(calls[1], format!("send {first}"));
            assert_eq!(calls[4], format!("send {rest}"));
        }
    }

    #[test]
    fn a_target_that_takes_no_keys_is_sent_none() {
        let (outcome, calls) = run("abc", &[false], &[], None);
        assert_eq!(outcome, Err(ProbeBurstError::NotReady));
        assert_eq!(calls, ["ready"]);
    }

    #[test]
    fn a_first_key_that_never_shows_holds_the_rest_back() {
        for text in ["a", "abc"] {
            let (outcome, calls) = run(text, &[true], &[false], None);
            assert_eq!(outcome, Err(ProbeBurstError::FirstKeyUnlanded));
            assert_eq!(calls, ["ready", "send a", "confirm a"]);
        }
    }

    #[test]
    fn a_field_that_advances_after_one_character_does_not_pass_the_rest_on() {
        let (outcome, calls) = run("1234", &[true, false], &[true], None);
        assert_eq!(outcome, Err(ProbeBurstError::LostAfterFirst));
        assert_eq!(calls, ["ready", "send 1", "confirm 1", "ready"]);
    }

    #[test]
    fn a_burst_that_does_not_show_whole_is_unconfirmed_and_not_sent_again() {
        let (outcome, calls) = run("abc", &[true, true], &[true, false], None);
        assert_eq!(outcome, Err(ProbeBurstError::BurstUnconfirmed));
        assert_eq!(calls.iter().filter(|c| c.starts_with("send")).count(), 2);
    }

    #[test]
    fn a_failed_send_ends_the_typing_with_its_error() {
        let (outcome, calls) = run("abc", &[true], &[], Some("a"));
        assert_eq!(outcome, Err(ProbeBurstError::Send("cannot post a".into())));
        assert_eq!(calls, ["ready", "send a"]);

        let (outcome, calls) = run("abc", &[true, true], &[true], Some("bc"));
        assert_eq!(outcome, Err(ProbeBurstError::Send("cannot post bc".into())));
        assert_eq!(calls.last().unwrap(), "send bc");
    }
}
