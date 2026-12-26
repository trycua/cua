// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Retyping the end of a text that the target dropped.

use std::time::Duration;

/// How long a target gets to take posted keys before it is read.
const DELIVERY_PAUSE: Duration = Duration::from_millis(40);
const MAX_TAIL_RETRIES: usize = 2;

#[derive(Debug, PartialEq, Eq)]
enum TailPlan {
    /// Nothing provable to repair (complete, nothing landed, or garbled).
    Done,
    /// The target dropped the end of the text; type exactly this tail.
    Retype(String),
}

/// Map CRLF and a bare CR to LF, as keyboard dispatch sends each as one Enter.
pub fn normalize_newlines(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\r', "\n")
}

/// Decide whether a typing diff can be repaired by retyping a tail. A field
/// that the whole text was typed into, at the caret or over a selection, is
/// done. Otherwise only a non-empty strict prefix of the requested text counts:
/// an empty insert means the target ignores WM_CHAR (retrying cannot help), and
/// a non-prefix insert is reordered or garbled (retyping would make it worse).
fn plan_tail_retry(before: &str, after: &str, requested: &str) -> TailPlan {
    let w: Vec<char> = normalize_newlines(requested).chars().collect();
    let b: Vec<char> = normalize_newlines(before).chars().collect();
    let a: Vec<char> = normalize_newlines(after).chars().collect();
    if typed_over(&b, &a, &w) {
        return TailPlan::Done;
    }
    let p = b.iter().zip(a.iter()).take_while(|(x, y)| x == y).count();
    let s = b[p..]
        .iter()
        .rev()
        .zip(a[p..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let got = &a[p..a.len() - s];
    if got.is_empty() || got.len() >= w.len() || !w.starts_with(got) {
        return TailPlan::Done;
    }
    TailPlan::Retype(w[got.len()..].iter().collect())
}

/// True when `after` is a prefix of `before`, then all of `typed`, then a
/// suffix of `before`, with the prefix and suffix not overlapping in `before`:
/// the text was typed at a caret or over a selection. A drop whose missing tail
/// happens to equal the text after the caret reads the same way; it is left
/// alone, because retyping a real selection replacement duplicates text.
fn typed_over(before: &[char], after: &[char], typed: &[char]) -> bool {
    let p = before
        .iter()
        .zip(after.iter())
        .take_while(|(x, y)| x == y)
        .count();
    let tail = before
        .iter()
        .rev()
        .zip(after.iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    after
        .len()
        .checked_sub(typed.len())
        .filter(|room| *room <= before.len())
        .is_some_and(|room| {
            (room.saturating_sub(tail)..=p.min(room)).any(|q| after[q..q + typed.len()] == *typed)
        })
}

/// Poll `read` until two consecutive reads agree (or ~600 ms pass), so the
/// diff is taken after the target has drained its queue.
fn settle_value(read: impl Fn() -> Option<String>, mut last: Option<String>) -> Option<String> {
    for _ in 0..20 {
        std::thread::sleep(std::time::Duration::from_millis(30));
        let now = read();
        if now == last {
            return now;
        }
        last = now;
    }
    last
}

/// After the keys of `requested` were `sent`, read the field back, wait for it
/// to settle, and `retype` only the tail the target dropped. Bounded; never
/// retypes unless a non-empty strict prefix of the text is proven to be there.
/// Returns the last send's result and the last value read.
pub fn retype_dropped_tail<E>(
    before: Option<&str>,
    requested: &str,
    mut sent: Result<(), E>,
    read: impl Fn() -> Option<String>,
    mut retype: impl FnMut(&str) -> Result<(), E>,
) -> (Result<(), E>, Option<String>) {
    std::thread::sleep(DELIVERY_PAUSE);
    let mut after = read();
    for _ in 0..MAX_TAIL_RETRIES {
        if sent.is_err() {
            break;
        }
        after = settle_value(&read, after);
        let (Some(before), Some(seen)) = (before, after.as_deref()) else {
            break;
        };
        let TailPlan::Retype(tail) = plan_tail_retry(before, seen, requested) else {
            break;
        };
        sent = retype(&tail);
        std::thread::sleep(DELIVERY_PAUSE);
        after = read();
    }
    (sent, after)
}

/// Whether the field changed into a value that holds the requested text.
pub fn typed_text_observed(
    before: Option<&str>,
    after: Option<&str>,
    requested_text: &str,
) -> bool {
    // Windows edit controls store Enter as CRLF, so compare with newlines
    // normalized or a multiline insert that landed reads as dropped (#7712).
    let chars = |s: &str| normalize_newlines(s).chars().collect::<Vec<char>>();
    matches!(
        (before, after),
        (Some(before), Some(after))
            if before != after
                && (normalize_newlines(after).contains(&normalize_newlines(requested_text))
                    || typed_over(&chars(before), &chars(after), &chars(requested_text)))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Type `text` into a field that starts empty and takes at most `room`
    /// characters of each send, and answer what was retyped.
    fn typed(text: &str, room: usize, fails: bool) -> (Result<(), &'static str>, String, usize) {
        let field = std::cell::RefCell::new(text.chars().take(room).collect::<String>());
        let mut sends = 0;
        let (sent, after) = retype_dropped_tail(
            Some(""),
            text,
            Ok(()),
            || Some(field.borrow().clone()),
            |tail| {
                sends += 1;
                field.borrow_mut().extend(tail.chars().take(room));
                if fails {
                    return Err("gone");
                }
                Ok(())
            },
        );
        (sent, after.unwrap(), sends)
    }

    #[test]
    fn a_dropped_tail_is_retyped_a_bounded_number_of_times() {
        assert_eq!(typed("hello", 9, false), (Ok(()), "hello".into(), 0));
        assert_eq!(typed("hello", 3, false), (Ok(()), "hello".into(), 1));
        assert_eq!(typed("hello", 1, false), (Ok(()), "hel".into(), 2));
        assert_eq!(typed("hello", 1, true), (Err("gone"), "he".into(), 1));
        let unread = retype_dropped_tail(
            None,
            "hello",
            Ok::<_, ()>(()),
            || Some("he".into()),
            |_| panic!("retyped without knowing the value before"),
        );
        assert_eq!(unread, (Ok(()), Some("he".into())));
    }

    #[test]
    fn complete_insert_needs_no_retry() {
        assert_eq!(plan_tail_retry("ab", "abXY\r\nZ", "XY\nZ"), TailPlan::Done);
    }

    #[test]
    fn text_that_replaced_a_selection_ending_like_it_is_not_retyped() {
        assert_eq!(plan_tail_retry("c", "abc", "abc"), TailPlan::Done);
        assert_eq!(plan_tail_retry("xyz", "abz", "abz"), TailPlan::Done);
        assert_eq!(plan_tail_retry("c", "abc", "ab"), TailPlan::Done);
        assert_eq!(plan_tail_retry("10", "110", "110"), TailPlan::Done);
        assert_eq!(plan_tail_retry("c", "cc", "cc"), TailPlan::Done);
        assert_eq!(plan_tail_retry("ab", "abab", "abab"), TailPlan::Done);
    }

    #[test]
    fn dropped_tail_is_retyped() {
        assert_eq!(
            plan_tail_retry("", "hello wo", "hello world!"),
            TailPlan::Retype("rld!".into())
        );
    }

    #[test]
    fn insert_in_the_middle_is_diffed() {
        assert_eq!(
            plan_tail_retry("ad", "abcd", "bcXY"),
            TailPlan::Retype("XY".into())
        );
    }

    #[test]
    fn nothing_landed_or_garbled_is_not_retyped() {
        assert_eq!(plan_tail_retry("x", "x", "abc"), TailPlan::Done);
        assert_eq!(plan_tail_retry("", "acb", "abc"), TailPlan::Done);
    }

    #[test]
    fn observes_only_a_changed_value_containing_the_requested_text() {
        assert!(typed_text_observed(
            Some("prefix"),
            Some("prefixhello"),
            "hello"
        ));
        assert!(!typed_text_observed(None, None, "hello"));
        assert!(!typed_text_observed(Some("hello"), Some("hello"), "hello"));
        assert!(!typed_text_observed(Some(""), Some("h"), "hello"));
        assert!(!typed_text_observed(
            Some("before"),
            Some("different"),
            "hello"
        ));
    }

    #[test]
    fn text_typed_over_a_selection_is_observed_and_an_unchanged_value_is_not() {
        assert!(!typed_text_observed(Some(""), Some("ab"), "a\rb"));
        assert!(typed_text_observed(Some(""), Some("a\r\nb"), "a\rb"));
        assert!(typed_text_observed(Some(""), Some("a\r\nb"), "a\nb"));
        assert!(typed_text_observed(Some("10"), Some("110"), "110"));
        assert!(typed_text_observed(Some("xyz"), Some("abz"), "abz"));
        assert!(!typed_text_observed(Some("abc"), Some("abc"), "abc"));
        assert!(!typed_text_observed(
            Some("hello world"),
            Some("hello world"),
            "lo"
        ));
    }
    #[test]
    fn crlf_stored_multiline_text_is_observed() {
        // Issue #7712: classic Notepad's Edit control stores each Enter as CRLF.
        assert!(typed_text_observed(
            Some(""),
            Some("hello\r\n你好\r\ntest"),
            "hello\n你好\ntest"
        ));
        // Contained after normalization, though the field also changed elsewhere.
        assert!(typed_text_observed(
            Some("old"),
            Some("new hello\r\n你好\r\ntest!"),
            "hello\n你好\ntest"
        ));
        assert!(!typed_text_observed(
            Some("old"),
            Some("new hello\r\n你好"),
            "hello\n你好\ntest"
        ));
    }
}
