// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `set_value` on a native Win32 edit control (the `Edit` class, and the
//! WinForms `TextBox` subclass `WindowsForms10.EDIT.*`).
//!
//! The UIA proxy for a multiline edit, such as classic Notepad's text area,
//! can expose a ValuePattern that `set_value` cannot use (#7713), and a
//! ValuePattern write that does land is a `WM_SETTEXT`, which a multiline
//! edit never reports to its parent (no `EN_CHANGE`) and which clears the
//! edit's modified flag. This module replaces the text the way typing does:
//! `EM_SETSEL` over the whole text, then `EM_REPLACESEL`, which the edit
//! treats as a user edit (it sends `EN_UPDATE` / `EN_CHANGE`, marks the text
//! modified and records an undo step), without focusing or raising the
//! window. The system marshals these messages across processes.

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongW, GWL_STYLE};

use super::combo::{class_name, send, wide, window_text};

const ES_MULTILINE: i32 = 0x0004;
const ES_PASSWORD: i32 = 0x0020;
pub(crate) const ES_READONLY: i32 = 0x0800;
const EM_SETSEL: u32 = 0x00B1;
pub(crate) const EM_REPLACESEL: u32 = 0x00C2;

/// A native edit control found behind a UIA element.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Edit {
    pub hwnd: isize,
    pub multiline: bool,
    pub read_only: bool,
}

/// What [`set_value`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditWrite {
    /// The control already held this text; nothing was sent.
    pub unchanged: bool,
    /// The control's text read back afterwards.
    pub readback: Option<String>,
}

/// `true` for the Win32 edit class and the WinForms `TextBox` subclass, not
/// RichEdit (whose messages differ) or anything else containing "edit".
pub fn is_edit_class(class: &str) -> bool {
    let class = class.to_ascii_lowercase();
    class == "edit" || (class.starts_with("windowsforms") && class.contains(".edit."))
}

/// Line breaks as the edit stores them: a multiline edit breaks lines only on
/// CR LF, so a lone LF or CR is written as CR LF. A single-line edit keeps
/// the text as given.
pub fn text_for_edit(value: &str, multiline: bool) -> String {
    if !multiline {
        return value.to_owned();
    }
    let mut out = String::with_capacity(value.len() + 8);
    let mut chars = value.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push_str("\r\n");
            }
            '\n' => out.push_str("\r\n"),
            c => out.push(c),
        }
    }
    out
}

/// Whether the control reads back the text that was written.
pub fn write_verified(write: &EditWrite, value: &str, multiline: bool) -> bool {
    write.readback.as_deref() == Some(text_for_edit(value, multiline).as_str())
}

/// The native edit control behind a UIA element's window handle. Password
/// edits are left to the UIA write: their text cannot be read back across
/// processes.
pub fn edit_for_window(raw: isize) -> Option<Edit> {
    if raw == 0 || !is_edit_class(&class_name(raw)) {
        return None;
    }
    let style = unsafe { GetWindowLongW(HWND(raw as *mut _), GWL_STYLE) };
    if style & ES_PASSWORD != 0 {
        return None;
    }
    Some(Edit {
        hwnd: raw,
        multiline: style & ES_MULTILINE != 0,
        read_only: style & ES_READONLY != 0,
    })
}

/// Replace the edit's whole text with `value`, as described in the module
/// docs. A read-only edit is refused without sending anything.
pub fn set_value(edit: Edit, value: &str) -> anyhow::Result<EditWrite> {
    if edit.read_only {
        anyhow::bail!("the edit control is read-only");
    }
    let text = text_for_edit(value, edit.multiline);
    if window_text(edit.hwnd).as_deref() == Some(text.as_str()) {
        return Ok(EditWrite {
            unchanged: true,
            readback: Some(text),
        });
    }
    let wide_text = wide(&text);
    send(edit.hwnd, EM_SETSEL, 0, -1)
        .ok_or_else(|| anyhow::anyhow!("the edit control did not answer EM_SETSEL"))?;
    send(edit.hwnd, EM_REPLACESEL, 1, wide_text.as_ptr() as isize)
        .ok_or_else(|| anyhow::anyhow!("the edit control did not answer EM_REPLACESEL"))?;
    Ok(EditWrite {
        unchanged: false,
        readback: window_text(edit.hwnd),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_classes_include_winforms_text_boxes_but_not_rich_edit() {
        assert!(is_edit_class("Edit"));
        assert!(is_edit_class("EDIT"));
        assert!(is_edit_class("WindowsForms10.EDIT.app.0.141b42a_r6_ad1"));
        assert!(!is_edit_class("RichEdit20W"));
        assert!(!is_edit_class("RICHEDIT50W"));
        assert!(!is_edit_class("WindowsForms10.RichEdit20W.app.0.1"));
        assert!(!is_edit_class("ComboBox"));
    }

    #[test]
    fn multiline_text_breaks_lines_on_crlf_only() {
        assert_eq!(text_for_edit("a\nb\r\nc\rd", true), "a\r\nb\r\nc\r\nd");
        assert_eq!(text_for_edit("\n\n", true), "\r\n\r\n");
        assert_eq!(text_for_edit("a\nb", false), "a\nb");
        assert_eq!(text_for_edit("\u{4e2d}\u{6587}", true), "\u{4e2d}\u{6587}");
    }

    #[test]
    fn verification_compares_against_the_stored_line_breaks() {
        let read = |text: &str| EditWrite {
            unchanged: false,
            readback: Some(text.to_owned()),
        };
        assert!(write_verified(&read("a\r\nb"), "a\nb", true));
        assert!(!write_verified(&read("a\r\n"), "a\nb", true));
        // An edit with a text limit truncates EM_REPLACESEL: a partial
        // readback is a failed write.
        assert!(!write_verified(&read("abc"), "abcdef", false));
        assert!(!write_verified(
            &EditWrite {
                unchanged: false,
                readback: None
            },
            "a",
            false
        ));
    }
}
