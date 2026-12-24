// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Keep a document's edited state in step with accessibility text writes.
//!
//! An `AXValue` write, or an `AXSelectedText` insert, changes an `NSTextView`'s
//! text without going through its edit model: no undo entry is registered and
//! the `NSDocument` is not marked edited. TextEdit then never autosaves the
//! change, and closing or saving keeps the old content on disk (Bench v2
//! DS-07). Key events do go through the edit model.
//!
//! After an AX write that changed the text body of a document window (an
//! `AXTextArea` outside web content, in a window whose `AXDocument` is a
//! `file://` URL), this sends one net-zero edit as key events (a space and a
//! backspace), which registers the change with the document without changing
//! its content, and checks that the text did not move. There is no
//! accessibility readback of the edited state: `AXEdited` on the close button
//! stays false for autosave-in-place documents even after a typed edit (VM
//! check, TextEdit, 11 Oct 2026); TextEdit's autosave writing the new text is
//! the evidence.

use std::time::Duration;

use crate::ax::bindings::{
    copy_element_attr, copy_string_attr, kAXValueCFRangeType, AXUIElementRef,
    AXUIElementSetAttributeValue, AXValueCreate,
};

/// What the document's edited mark showed after an AX text write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocumentEdited {
    /// The element is not in a document window, so there is nothing to save.
    NotADocument,
    /// The driver sent a net-zero key edit and the text did not move.
    Marked,
    /// The key edit could not be sent to this window, or the text moved. A
    /// save may keep the old content.
    NotMarked,
}

impl DocumentEdited {
    /// A sentence for the tool result, or nothing when there is nothing to say.
    pub fn note(self) -> &'static str {
        match self {
            DocumentEdited::NotADocument => "",
            DocumentEdited::Marked => {
                " A net-zero key edit (space, backspace) was sent so the document registers the \
                 change and saves it; an accessibility write alone does not."
            }
            DocumentEdited::NotMarked => {
                " Warning: the document is not marked edited, so saving or closing it may keep \
                 the old content. Type the text with key events instead (click the field, then \
                 type_text), or edit it in the foreground."
            }
        }
    }

    /// The structured value, `None` when the element is not in a document.
    pub fn structured(self) -> Option<bool> {
        match self {
            DocumentEdited::NotADocument => None,
            DocumentEdited::NotMarked => Some(false),
            DocumentEdited::Marked => Some(true),
        }
    }
}

#[repr(C)]
struct CfRange {
    location: isize,
    length: isize,
}

/// The raw `AXDocument` attribute of `element`'s enclosing window, if any.
///
/// # Safety
/// `element` must be a live `AXUIElementRef`.
unsafe fn window_document_url(element: AXUIElementRef) -> Option<String> {
    let window = copy_element_attr(element, "AXWindow")?;
    let document = copy_string_attr(window, "AXDocument");
    core_foundation::base::CFRelease(window as _);
    document
}

/// The file behind an element that is a document's text body, or `None` when
/// the element is anything else.
///
/// `AXDocument` alone does not make a window a document: browsers put the
/// active tab's URL there and terminals the working directory. The key edit
/// is not harmless there: a backspace that lands without its space eats the
/// last character (#10308).
/// `in_web_content` walks the element's ancestors, so it is asked last.
fn document_body_path(
    role: Option<&str>,
    ax_document: Option<&str>,
    bundle_id: Option<&str>,
    in_web_content: impl FnOnce() -> bool,
) -> Option<std::path::PathBuf> {
    if role != Some("AXTextArea") || bundle_id.is_some_and(crate::terminal::is_terminal_bundle_id) {
        return None;
    }
    let path = crate::apple_events::file_url_to_path(ax_document?)?;
    (!in_web_content()).then_some(path)
}

/// Whether the app's key window (its `AXFocusedWindow`) is the element's
/// window, so pid-routed key events reach this text and not another window.
///
/// # Safety
/// `element` must be a live `AXUIElementRef`.
unsafe fn keys_reach_element_window(pid: i32, element: AXUIElementRef) -> bool {
    let Some(window) = copy_element_attr(element, "AXWindow") else {
        return false;
    };
    let own = crate::ax::bindings::ax_get_window_id(window);
    core_foundation::base::CFRelease(window as _);
    own.is_some() && crate::ax::bindings::focused_window_id_of_pid(pid).map(|w| w.own) == own
}

/// After an AX text write on `element` (in `pid`) that changed its value, make
/// sure its document is marked edited. See the module docs.
///
/// # Safety
/// `element` must be a live `AXUIElementRef` for the duration of the call.
/// `caret_to_end` puts the caret at the end first (after replacing the whole
/// value); otherwise the edit happens at the caret, which an insert leaves
/// collapsed just after the inserted text.
pub unsafe fn ensure_marked_after_ax_write(
    pid: i32,
    element: AXUIElementRef,
    caret_to_end: bool,
) -> DocumentEdited {
    let bundle_id = crate::apps::bundle_id_for_pid(pid);
    let Some(path) = document_body_path(
        copy_string_attr(element, "AXRole").as_deref(),
        window_document_url(element).as_deref(),
        bundle_id.as_deref(),
        || crate::input::ax_actions::element_in_web_content(element),
    ) else {
        return DocumentEdited::NotADocument;
    };
    if keys_reach_element_window(pid, element) {
        return send_net_zero_edit(pid, element, caret_to_end);
    }
    // With several windows open, the app's key window is another document,
    // and pid-routed keys go there. Make this window key inside the app
    // through its focus record (no activation, no raise; the user's window
    // keeps key status), send the net-zero edit, and hand key back. The
    // app's AXFocusedWindow does not follow a focus record, so the proof is
    // the document's own modified flag, read through the app's scripting
    // interface (only when Automation is already allowed).
    let Some(own) = element_window_id(element) else {
        return DocumentEdited::NotMarked;
    };
    let Some(bundle_id) = bundle_id else {
        return DocumentEdited::NotMarked;
    };
    // A document that already has unsaved changes autosaves its whole text,
    // the accessibility write included; no keys are needed.
    match crate::apple_events::document_modified(&bundle_id, &path) {
        Some(true) => return DocumentEdited::Marked,
        // Without the readback the edit cannot be proven; send nothing.
        None => return DocumentEdited::NotMarked,
        Some(false) => {}
    }
    let previous = crate::ax::bindings::focused_window_id_of_pid(pid).map(|w| w.own);
    if !crate::input::skylight::activate_without_raise_with(pid, own, false) {
        return DocumentEdited::NotMarked;
    }
    std::thread::sleep(Duration::from_millis(120));
    let sent = send_net_zero_edit(pid, element, caret_to_end);
    if let Some(previous) = previous {
        crate::input::skylight::activate_without_raise_with(pid, previous, false);
    }
    if sent == DocumentEdited::Marked
        && crate::apple_events::document_modified(&bundle_id, &path) == Some(true)
    {
        DocumentEdited::Marked
    } else {
        DocumentEdited::NotMarked
    }
}

/// Type a space and a backspace into `element` and check the text did not
/// move.
unsafe fn send_net_zero_edit(
    pid: i32,
    element: AXUIElementRef,
    caret_to_end: bool,
) -> DocumentEdited {
    if caret_to_end {
        caret_to_end_of(element);
    }
    let _ = crate::input::ax_actions::focus_element(element as usize);
    let before = copy_string_attr(element, "AXValue");
    if crate::input::keyboard::press_key(pid, "space", &[]).is_err()
        || crate::input::keyboard::press_key(pid, "delete", &[]).is_err()
    {
        return DocumentEdited::NotMarked;
    }
    // Let the two keys land, then check they cancelled out.
    std::thread::sleep(Duration::from_millis(150));
    if copy_string_attr(element, "AXValue") == before {
        DocumentEdited::Marked
    } else {
        DocumentEdited::NotMarked
    }
}

/// The CGWindowID of the window `element` sits in.
///
/// # Safety
/// `element` must be a live `AXUIElementRef`.
unsafe fn element_window_id(element: AXUIElementRef) -> Option<u32> {
    let window = copy_element_attr(element, "AXWindow")?;
    let id = crate::ax::bindings::ax_get_window_id(window);
    core_foundation::base::CFRelease(window as _);
    id
}

/// Collapse the selection to the end of the text.
///
/// # Safety
/// `element` must be a live `AXUIElementRef`.
unsafe fn caret_to_end_of(element: AXUIElementRef) {
    let len = copy_string_attr(element, "AXValue")
        .map(|v| v.encode_utf16().count())
        .unwrap_or(0);
    let range = CfRange {
        location: len as isize,
        length: 0,
    };
    let value = AXValueCreate(kAXValueCFRangeType, &range as *const CfRange as *const _);
    if !value.is_null() {
        use core_foundation::{base::TCFType, string::CFString};
        let attr = CFString::new("AXSelectedTextRange");
        let _ = AXUIElementSetAttributeValue(element, attr.as_concrete_TypeRef(), value as _);
        core_foundation::base::CFRelease(value as _);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_body(role: &str, ax_document: Option<&str>, bundle_id: &str, in_web: bool) -> bool {
        document_body_path(Some(role), ax_document, Some(bundle_id), || in_web).is_some()
    }

    #[test]
    fn a_text_area_backed_by_a_file_is_a_document_body() {
        // .rtfd and .pages documents are directories on disk.
        for url in [
            "file:///tmp/my%20draft.rtf",
            "file:///tmp/rich_note.rtfd/",
            "file:///tmp/report.pages",
        ] {
            assert!(
                is_body("AXTextArea", Some(url), "com.apple.TextEdit", false),
                "{url}"
            );
        }
    }

    #[test]
    fn browser_fields_are_not_document_bodies() {
        // #10308: Chrome puts the active tab's URL in the window's AXDocument.
        let chrome = "com.google.Chrome";
        for (role, url, in_web) in [
            ("AXTextField", "https://example.com/", true),
            ("AXTextField", "https://example.com/", false),
            ("AXTextArea", "https://example.com/", true),
            ("AXTextField", "file:///tmp/page.html", false),
            ("AXTextArea", "file:///tmp/page.html", true),
        ] {
            assert!(
                !is_body(role, Some(url), chrome, in_web),
                "{role} {url} in_web={in_web}"
            );
        }
    }

    #[test]
    fn terminals_and_windows_without_a_file_are_not_document_bodies() {
        assert!(!is_body(
            "AXTextArea",
            Some("file:///tmp/project/"),
            "com.apple.Terminal",
            false
        ));
        for url in [None, Some(""), Some("about:blank")] {
            assert!(
                !is_body("AXTextArea", url, "com.example.App", false),
                "{url:?}"
            );
        }
    }
}
