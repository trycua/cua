// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What an element holds: its text, value and name, never a password.

use super::*;

/// Most characters of Text content one walked node reads.
pub(super) const TEXT_READ_CAP: i32 = 4096;

/// A terminal widget (VTE's `terminal` role) publishes its buffer through the
/// Text interface only: no EditableText, no Value. Its buffer is its value.
pub(super) fn is_terminal_role(role_lower: &str) -> bool {
    role_lower == "terminal"
}

/// The `[start, end)` character range of a `count`-character Text the walk
/// reads: the first [`TEXT_READ_CAP`] characters, or for a terminal the last
/// ones, where its newest output is.
pub(super) fn text_read_range(count: i32, terminal: bool) -> (i32, i32) {
    let count = count.max(0);
    if terminal {
        ((count - TEXT_READ_CAP).max(0), count)
    } else {
        (0, count.min(TEXT_READ_CAP))
    }
}

/// Whether a walked node's `Text`-interface content represents editable user
/// text that should be surfaced as `value`.
///
/// GTK and Qt publish `org.a11y.atspi.EditableText` in `GetInterfaces()`,
/// whereas Chromium and Electron (`AXPlatformNodeAuraLinux`) omit
/// `EditableText` from `GetInterfaces()` on `<input>`, `<textarea>`,
/// `role="textbox"`, and the browser omnibox and instead expose `role = "entry"`
/// with `State::Editable` in `GetState()`. `State::Editable` without
/// `Interface::EditableText` is restricted to `entry` nodes so child
/// paragraphs, links, and sections inside a Chromium `contenteditable` editor
/// (which also inherit `State::Editable`) do not repeat the editor's text as
/// their own `value`. Password fields never surface their text content.
pub(super) fn is_editable_text_node(
    has_editable: bool,
    editable_state: bool,
    role_lower: &str,
) -> bool {
    (has_editable || (editable_state && role_lower == "entry")) && !is_password_role(role_lower)
}

/// Whether `text` consists solely of ATK embedded-object replacement
/// characters (`\u{fffc}`) and optional whitespace (for example, an empty
/// rich-text container exposing one `\u{fffc}` placeholder per child block).
/// Pure whitespace without `\u{fffc}` is not treated as a placeholder so
/// intentionally typed spaces stay valid values.
pub(super) fn is_placeholder_only_text(text: &str) -> bool {
    text.contains('\u{fffc}')
        && text
            .trim_matches(|c: char| c.is_whitespace() || c == '\u{fffc}')
            .is_empty()
}

/// Normalizes `Text`-interface read-back after a write: an empty rich-text
/// container exposing only ATK embedded-object placeholders (`\u{fffc}`) reads
/// back as empty (`""`), matching an empty `<input>`.
pub(super) fn normalize_text_readback(text: String) -> String {
    if is_placeholder_only_text(&text) {
        String::new()
    } else {
        text
    }
}

/// The `value` of one walked node: its Value-interface value, else, for an
/// editable text widget or a terminal without a Value interface, its
/// non-empty Text content (the typed string, or the terminal buffer). A
/// SpinButton implements Text and Value, so it keeps its numeric value.
/// Callers pass `is_editable_text: false` for password fields and `true` for a
/// terminal; ATK embedded-object placeholders (`\u{fffc}`) alone on an empty
/// rich-text container do not count as typed text.
pub(super) fn editable_text_value(
    is_editable_text: bool,
    has_value: bool,
    value: Option<String>,
    text_content: &str,
) -> Option<String> {
    if value.is_some()
        || has_value
        || !is_editable_text
        || text_content.is_empty()
        || is_placeholder_only_text(text_content)
    {
        return value;
    }
    Some(text_content.to_owned())
}

/// Whether a lowercased AT-SPI role is a password field, whose Text is its
/// mask rather than its value.
pub(super) fn is_password_role(role_lower: &str) -> bool {
    role_lower.contains("password")
}

/// The `(value, name)` the walk records for a node from its Text content.
///
/// An editable text widget's typed content is its value, reported separately
/// from its name (parity with macOS AXValue and the Windows ValuePattern).
/// Without it a named entry ("Note") hides what it holds from
/// `elements[].value`. A terminal's buffer is likewise its
/// value: VTE publishes it through Text alone (#7568). A password field's
/// content is never promoted to its value or name.
///
/// An unnamed text widget is also named after its Text content (unless it is a
/// password field or contains only whitespace / `\u{fffc}` embedded-object
/// placeholders). A value control (GtkSpinButton implements AtkText with its
/// formatted number) is not, or four spin buttons would all read "0.0". Nor is
/// a terminal: its buffer is already its value, and an indexed row does not
/// repeat it (see [`terminal_display_name`] for one that is not indexed).
pub(super) fn promote_text_content(
    role_lower: &str,
    has_editable: bool,
    editable_state: bool,
    has_value: bool,
    value: Option<String>,
    text_content: String,
    mut name: String,
) -> (Option<String>, String) {
    let terminal = is_terminal_role(role_lower);
    let password = is_password_role(role_lower);
    let text_is_value =
        is_editable_text_node(has_editable, editable_state, role_lower) || (terminal && !password);
    let value = editable_text_value(text_is_value, has_value, value, &text_content);
    let has_display_text = !text_content
        .trim_matches(|c: char| c.is_whitespace() || c == '\u{fffc}')
        .is_empty();
    if name.trim().is_empty() && has_display_text && !has_value && !terminal && !password {
        name = text_content;
    }
    (value, name)
}

/// Whether [`promote_text_content`] can use a node's Text content at all, so
/// the walk reads it only then.
pub(super) fn text_content_matters(
    role_lower: &str,
    has_editable: bool,
    editable_state: bool,
    has_value: bool,
    name: &str,
) -> bool {
    if has_value || is_password_role(role_lower) {
        return false;
    }
    let is_value = is_editable_text_node(has_editable, editable_state, role_lower)
        || is_terminal_role(role_lower);
    is_value || name.trim().is_empty()
}

/// The display name of a terminal once the walk knows whether it is indexed.
/// An indexed terminal shows its buffer as `value`. One that is not indexed
/// renders as a display-only row, which shows only its name, so an unnamed
/// one is named after its buffer as before rather than vanish.
pub(super) fn terminal_display_name(
    terminal: bool,
    indexable: bool,
    name: String,
    value: Option<&str>,
) -> String {
    match value {
        Some(buffer) if terminal && !indexable && name.trim().is_empty() => buffer.to_owned(),
        _ => name,
    }
}

#[derive(Clone, Copy)]
pub(super) struct ValueRead {
    pub(super) value: bool,
    pub(super) text: bool,
    pub(super) selection: bool,
    pub(super) anchor_caret: bool,
}

pub(super) async fn read_value_on(
    conn: &AccessibilityConnection,
    acc: &AccessibleProxy<'_>,
    role: &str,
    proxies: &atspi::proxy::proxy_ext::Proxies<'_>,
    object_ref: Option<&ObjectRef>,
    opts: ValueRead,
) -> ReadbackValue {
    if opts.value {
        if let Some(Ok(vp)) = call(proxies.value()).await {
            if let Some(Ok(v)) = call(vp.current_value()).await {
                return ReadbackValue::Complete(format_value(v));
            }
        }
    }
    let role_lower = role.to_ascii_lowercase();
    if opts.text && !is_password_role(&role_lower) {
        if let Some(Ok(tp)) = call(proxies.text()).await {
            // Require a real non-negative character count: defaulting an error
            // or timeout to 0 would fabricate an empty string and turn a lost
            // read into a false suspected_noop.
            if let Some(count) = call(tp.character_count())
                .await
                .and_then(Result::ok)
                .filter(|&count| count >= 0)
            {
                let terminal = is_terminal_role(&role_lower);
                let (start, end, truncated) = if opts.anchor_caret {
                    let caret = if count > TEXT_READ_CAP && !terminal {
                        call(tp.caret_offset()).await.and_then(Result::ok)
                    } else {
                        None
                    };
                    readback_text_range(count, caret, terminal, TEXT_READ_CAP)
                } else {
                    let (start, end) = text_read_range(count, terminal);
                    (start, end, count > TEXT_READ_CAP)
                };
                if let Some(Ok(t)) = call(tp.get_text(start, end)).await {
                    // Chromium can expose only the embedded menu object
                    // here, even after a successful selection. Try
                    // Selection below instead of reporting a mismatch.
                    if !role.eq_ignore_ascii_case("combo box") || t != "\u{fffc}" {
                        return if truncated {
                            ReadbackValue::Truncated(t)
                        } else {
                            ReadbackValue::Complete(normalize_text_readback(t))
                        };
                    }
                }
            }
        }
    }
    if opts.selection {
        let selected = match call(proxies.selection()).await {
            Some(Ok(selection)) => selected_child_name(conn, &selection).await,
            _ => None,
        };
        return selected.map_or(ReadbackValue::Unavailable, ReadbackValue::Complete);
    }
    if let Some(object_ref) = object_ref {
        if chromium_combo(acc, role).await {
            // Text is just the embedded-object marker on a select.
            for option in list_options(conn, &raw_ref(object_ref)).await.options {
                let Some(Ok(item)) = call(accessible_for(conn, &option.oref)).await else {
                    continue;
                };
                if matches!(call(item.get_state()).await, Some(Ok(state)) if state.contains(State::Selected))
                {
                    return ReadbackValue::Complete(option.name);
                }
            }
        }
    }
    ReadbackValue::Unavailable
}

pub(super) async fn read_before_write(
    conn: &AccessibilityConnection,
    acc: &AccessibleProxy<'_>,
    role: &str,
    opts: ValueRead,
    text: &str,
) -> ReadbackValue {
    if text.trim().is_empty() || (!opts.value && !opts.text) {
        return ReadbackValue::Unavailable;
    }
    let read = async {
        let Some(Ok(proxies)) = call(acc.proxies()).await else {
            return ReadbackValue::Unavailable;
        };
        read_value_on(conn, acc, role, &proxies, None, opts).await
    };
    before_write_reserve(read)
        .await
        .unwrap_or(ReadbackValue::Unavailable)
}

/// Current value of a cached element for read-back after a write: the
/// `Value` interface's number, else the `Text` content. `None` when the
/// element exposes neither (or does not answer in time). A password field's
/// Text is its mask (Chromium's bullets), never what was typed, so as in
/// [`promote_text_content`] it is not read back as the value; placeholder-only
/// ATK `\u{fffc}` text on an empty rich-text container reads back as `""`.
pub(crate) fn read_value_ref(object_ref: &ObjectRef) -> Result<Option<String>> {
    bounded_for(
        REF_ACTION_BUDGET,
        async {
            let conn = shared_connection().await?;
            let (acc, role) = live_accessible(conn, object_ref).await?;
            let ifaces = match call(acc.get_interfaces()).await {
                Some(Ok(ifaces)) => ifaces,
                _ => return Ok(None),
            };
            let proxies = match call(acc.proxies()).await {
                Some(Ok(proxies)) => proxies,
                _ => return Ok(None),
            };
            let opts = ValueRead {
                value: ifaces.contains(Interface::Value),
                text: ifaces.contains(Interface::Text),
                selection: ifaces.contains(Interface::Selection),
                anchor_caret: false,
            };
            Ok(
                read_value_on(conn, &acc, &role, &proxies, Some(object_ref), opts)
                    .await
                    .into_option(),
            )
        },
        || Err(anyhow!("read_value (cached element) timed out")),
    )
}

#[cfg(test)]
mod text_read_range_tests {
    use super::{text_read_range, TEXT_READ_CAP};

    #[test]
    fn terminal_reads_the_tail_of_a_long_buffer() {
        assert_eq!(
            text_read_range(10_000, true),
            (10_000 - TEXT_READ_CAP, 10_000)
        );
        assert_eq!(text_read_range(100, true), (0, 100));
    }

    #[test]
    fn other_text_reads_the_head() {
        assert_eq!(text_read_range(10_000, false), (0, TEXT_READ_CAP));
        assert_eq!(text_read_range(100, false), (0, 100));
    }
}

#[cfg(test)]
mod promote_text_content_tests {
    use super::{promote_text_content, terminal_display_name, text_content_matters};

    fn promote(role: &str, editable: bool, name: &str, text: &str) -> (Option<String>, String) {
        promote_text_content(role, editable, false, false, None, text.into(), name.into())
    }

    /// Chromium's text inputs: `State::Editable`, but no `EditableText`.
    fn promote_chromium(role: &str, name: &str, text: &str) -> (Option<String>, String) {
        promote_text_content(role, false, true, false, None, text.into(), name.into())
    }

    #[test]
    fn a_state_editable_entry_reports_its_text_as_its_value() {
        for (role, name, text, value) in [
            (
                "entry",
                "Customer name:",
                "Desktop Proof",
                Some("Desktop Proof"),
            ),
            // Blocks inside a rich-text editor inherit the editable state;
            // they must not repeat the editor's text.
            (
                "paragraph",
                "Repeated paragraph",
                "Repeated paragraph",
                None,
            ),
            // An object replacement character alone is no text.
            ("entry", "", "\u{fffc}", None),
            ("entry", "", "\u{fffc}\n\u{fffc}", None),
            ("entry", "", "   ", Some("   ")),
        ] {
            assert_eq!(
                promote_chromium(role, name, text),
                (value.map(String::from), name.into()),
                "{role} {text:?}"
            );
        }
        assert_eq!(
            promote_chromium("entry", "", "\u{fffc}hello"),
            (Some("\u{fffc}hello".into()), "\u{fffc}hello".into())
        );
        assert_eq!(
            promote("section", false, "", "\u{fffc}"),
            (None, String::new())
        );
    }

    #[test]
    fn a_password_field_never_leaks_its_text_into_its_name_or_value() {
        for name in ["", "  ", "Password"] {
            for role in ["password text", "password"] {
                let kept = (None, name.to_string());
                assert_eq!(promote(role, true, name, "secret"), kept);
                assert_eq!(promote_chromium(role, name, "secret"), kept);
            }
        }
    }

    #[test]
    fn terminal_buffer_is_the_value_not_the_name() {
        // VTE: role "terminal", Text only (no EditableText, no Value).
        assert_eq!(
            promote("terminal", false, "", "$ echo hi\nhi\n$ "),
            (Some("$ echo hi\nhi\n$ ".into()), String::new())
        );
        assert_eq!(
            promote("terminal", false, "Terminal", "$ ls\n"),
            (Some("$ ls\n".into()), "Terminal".into())
        );
    }

    #[test]
    fn non_editable_text_is_a_name_not_a_value() {
        assert_eq!(
            promote("label", false, "", "static"),
            (None, "static".into())
        );
    }

    #[test]
    fn editable_entry_keeps_value_and_name_fallback() {
        assert_eq!(
            promote("text", true, "", "typed"),
            (Some("typed".into()), "typed".into())
        );
        assert_eq!(
            promote("password text", true, "Password", "secret"),
            (None, "Password".into())
        );
    }

    #[test]
    fn text_content_is_read_whenever_it_would_show() {
        let mut skipped = 0;
        for role in [
            "label",
            "entry",
            "paragraph",
            "text",
            "password text",
            "terminal",
            "spin button",
        ] {
            for editable in [false, true] {
                for editable_state in [false, true] {
                    for has_value in [false, true] {
                        for name in ["", " ", "Named"] {
                            let node = |text: &str| {
                                let value = has_value.then(|| "1.0".to_owned());
                                promote_text_content(
                                    role,
                                    editable,
                                    editable_state,
                                    has_value,
                                    value,
                                    text.into(),
                                    name.into(),
                                )
                            };
                            if !text_content_matters(
                                role,
                                editable,
                                editable_state,
                                has_value,
                                name,
                            ) {
                                skipped += 1;
                                assert_eq!(
                                    node("content"),
                                    node(""),
                                    "{role} {editable} {editable_state} {has_value}"
                                );
                            }
                        }
                    }
                }
            }
        }
        assert!(skipped > 0);
        assert!(!text_content_matters("label", false, false, false, "Named"));
        assert!(text_content_matters(
            "entry",
            false,
            true,
            false,
            "Customer name:"
        ));
        assert!(!text_content_matters(
            "paragraph",
            false,
            true,
            false,
            "Named"
        ));
        assert!(!text_content_matters(
            "password text",
            false,
            true,
            false,
            ""
        ));
        assert!(!text_content_matters(
            "password text",
            true,
            false,
            false,
            ""
        ));
    }

    #[test]
    fn unindexed_unnamed_terminal_keeps_its_buffer_as_name() {
        assert_eq!(
            terminal_display_name(true, false, String::new(), Some("out")),
            "out"
        );
        assert_eq!(
            terminal_display_name(true, true, String::new(), Some("out")),
            ""
        );
        assert_eq!(
            terminal_display_name(true, false, "Term".into(), Some("out")),
            "Term"
        );
        assert_eq!(
            terminal_display_name(false, false, String::new(), Some("v")),
            ""
        );
    }
}

#[cfg(test)]
mod editable_text_value_tests {
    use super::{editable_text_value, is_editable_text_node, normalize_text_readback};

    #[test]
    fn chromium_state_editable_without_editable_text_iface_reports_value() {
        let editable = is_editable_text_node(false, true, "entry");
        assert!(editable);
        assert_eq!(
            editable_text_value(editable, false, None, "Emulation Desktop Proof").as_deref(),
            Some("Emulation Desktop Proof")
        );
        // Non-entry descendants inside Chromium rich-text editors inherit
        // State::Editable and must not duplicate the text as `value`, while
        // GTK/Qt nodes advertising Interface::EditableText still surface it.
        assert!(!is_editable_text_node(false, true, "paragraph"));
        assert!(!is_editable_text_node(false, true, "link"));
        assert!(!is_editable_text_node(false, true, "section"));
        assert!(is_editable_text_node(true, false, "text"));
    }

    #[test]
    fn password_fields_never_surface_value() {
        assert!(!is_editable_text_node(true, false, "password text"));
        assert!(!is_editable_text_node(false, true, "password text"));
        assert!(!is_editable_text_node(true, true, "password"));
    }

    #[test]
    fn empty_or_non_editable_text_has_no_value() {
        assert_eq!(editable_text_value(true, false, None, ""), None);
        assert_eq!(editable_text_value(true, false, None, "\u{fffc}"), None);
        assert_eq!(
            editable_text_value(true, false, None, "\u{fffc}\u{fffc}"),
            None
        );
        assert_eq!(
            editable_text_value(true, false, None, "\u{fffc} \n\u{fffc}"),
            None
        );
        assert_eq!(
            editable_text_value(true, false, None, "   ").as_deref(),
            Some("   ")
        );
        assert_eq!(
            editable_text_value(false, false, None, "static label"),
            None
        );
    }

    #[test]
    fn placeholder_only_readback_normalizes_to_empty_string() {
        assert_eq!(normalize_text_readback("\u{fffc}".into()), "");
        assert_eq!(normalize_text_readback("\u{fffc} \n\u{fffc}".into()), "");
        assert_eq!(normalize_text_readback(String::new()), "");
        assert_eq!(normalize_text_readback("   ".into()), "   ");
        assert_eq!(
            normalize_text_readback("\u{fffc}hello".into()),
            "\u{fffc}hello"
        );
        assert_eq!(normalize_text_readback("hello".into()), "hello");
    }

    #[test]
    fn value_interface_wins() {
        assert_eq!(
            editable_text_value(true, true, Some("3".into()), "3.0").as_deref(),
            Some("3")
        );
        assert_eq!(editable_text_value(true, true, None, "3.0"), None);
    }
}
