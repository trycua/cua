// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Private AT-SPI service. Its side channel verifies that a rejected or
//! unanswered replacement never becomes an insertion, and that an explicit
//! insertion uses the toolkit's length and caret units.

#![cfg(target_os = "linux")]

use platform_linux::atspi::native;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

/// What the application answers for `Application.ToolkitName`, and so the unit
/// its `InsertText` reads `length` in. `None` leaves the property unset.
const TOOLKITS: [Option<&str>; 3] = [Some("GTK"), Some("Qt"), None];

const SENTENCE: &str = "First draft — café, mañana.";

/// `length` the toolkit needs to insert all of `text`.
fn insert_length(toolkit: Option<&str>, text: &str) -> usize {
    match toolkit {
        Some("Qt") => text.encode_utf16().count(),
        _ => text.len(),
    }
}

/// Width of `text` in the unit the toolkit counts offsets in: Qt's bridge uses
/// QString indices (UTF-16 units), the others characters.
fn offset_width(toolkit: Option<&str>, text: &str) -> usize {
    match toolkit {
        Some("Qt") => text.encode_utf16().count(),
        _ => text.chars().count(),
    }
}

struct Fixture {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Fixture {
    fn new() -> Self {
        assert_eq!(std::env::var("CUA_PRIVATE_ATSPI_TEST").as_deref(), Ok("1"));
        let mut child = Command::new("/usr/bin/python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/rejecting_editable.py"
            ))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        let mut f = Self {
            child,
            input,
            output,
        };
        let ready = f.read();
        assert_eq!(ready["pid"], f.child.id());
        f
    }

    fn read(&mut self) -> Value {
        let mut line = String::new();
        self.output.read_line(&mut line).unwrap();
        serde_json::from_str(&line).expect("fixture readback")
    }

    fn request(&mut self, value: Value) -> Value {
        writeln!(self.input, "{value}").unwrap();
        self.input.flush().unwrap();
        self.read()
    }

    fn reset(&mut self, toolkit: Option<&str>, text: &str, caret: usize, mode: &str) {
        self.request(
            json!({"op": "reset", "toolkit": toolkit, "text": text, "caret": caret, "mode": mode}),
        );
    }

    fn state(&mut self) -> Value {
        self.request(json!({"op": "read"}))
    }

    fn set(&self, value: &str) -> anyhow::Result<()> {
        native::set_value(self.child.id(), 0, value)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

const WRITES: [(&str, usize, usize, &str, &str); 8] = [
    ("", 0, 0, SENTENCE, SENTENCE),
    ("", 0, 0, "ASCII unchanged", "ASCII unchanged"),
    ("", 0, 0, "🦀🙂", "🦀🙂"),
    ("", 0, 0, "e\u{301}", "e\u{301}"),
    ("café!", 4, 4, "", "café!"),
    ("é🦀Z", 2, 3, "— café", "é🦀— caféZ"),
    ("é🦀Z", 1, 1, "X", "éX🦀Z"),
    ("🦀🙂Z", 2, 4, "X", "🦀🙂XZ"),
];

/// The caret a toolkit reports for a row's position.
fn caret_for(toolkit: Option<&str>, characters: usize, utf16: usize) -> usize {
    match toolkit {
        Some("Qt") => utf16,
        _ => characters,
    }
}

#[test]
#[ignore = "needs a private dbus-run-session with at-spi2-core and Python dbus/GI"]
fn replacement_does_not_insert_after_decline_or_lost_reply() {
    let mut f = Fixture::new();
    for toolkit in TOOLKITS {
        for mode in ["accept", "reject", "set-error"] {
            f.reset(toolkit, "unchanged", 2, mode);
            let result = f.set("café");
            let actual = f.state();
            assert_eq!(actual["sets"], 1, "{toolkit:?} {mode}");
            assert_eq!(actual["inserts"], json!([]), "{toolkit:?} {mode}");
            if mode == "accept" {
                result.unwrap();
                assert_eq!(actual["text"], "café");
            } else {
                let error = result.unwrap_err();
                assert_eq!(
                    error.is::<native::InputMayHaveLanded>(),
                    mode == "set-error",
                    "{error:#}"
                );
                assert!(!native::is_no_value_route(&error));
                assert_eq!(actual["text"], "unchanged");
            }
        }
    }
}

#[test]
#[ignore = "needs a private dbus-run-session with at-spi2-core and Python dbus/GI"]
fn insert_text_writes_in_the_toolkit_unit() {
    let mut f = Fixture::new();
    for toolkit in TOOLKITS {
        for (initial, characters, utf16, text, expected) in WRITES {
            let caret = caret_for(toolkit, characters, utf16);
            f.reset(toolkit, initial, caret, "reject");
            let result = native::type_into_editable(f.child.id(), text);
            let actual = f.state();

            assert_eq!(actual["sets"], 0);
            if toolkit.is_none() && !text.is_ascii() {
                assert!(result.is_err(), "{text:?}");
                assert_eq!(actual["inserts"], json!([]));
                assert_eq!(actual["text"], initial);
                continue;
            }
            result.unwrap_or_else(|error| panic!("{toolkit:?} {text:?}: {error:#}"));
            assert_eq!(actual["text"], expected, "{toolkit:?}");
            assert_eq!(actual["caret"], caret + offset_width(toolkit, text));
            assert_eq!(
                actual["inserts"],
                json!([[caret, text, insert_length(toolkit, text)]])
            );
        }
    }
}

#[test]
#[ignore = "needs a private dbus-run-session with at-spi2-core and Python dbus/GI"]
fn insertion_preserves_existing_contents_on_refusal() {
    let mut f = Fixture::new();
    for mode in ["insert-error", "insert-false"] {
        f.reset(Some("GTK"), "unchanged", 2, mode);
        let error = native::type_into_editable(f.child.id(), "é").unwrap_err();
        let actual = f.state();
        assert_eq!(actual["sets"], 0);
        assert_eq!(actual["inserts"], json!([[2, "é", 2]]));
        assert_eq!(actual["text"], "unchanged");
        assert_eq!(
            error.is::<native::InputMayHaveLanded>(),
            mode == "insert-error",
            "{error:#}"
        );
    }
}
