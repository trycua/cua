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
//! After an AX write that changed the text of a native `AXTextArea` inside a
//! local document window (a non-browser, non-Electron, non-terminal control
//! outside web content whose window `AXDocument` is a `file://` URL), this
//! sends one net-zero edit as key events (a space and a backspace), which
//! registers the change with the document without changing its content, and
//! checks that the text did not move. There is no accessibility readback of the
//! edited state: `AXEdited` on the close button stays false for
//! autosave-in-place documents even after a typed edit (VM check, TextEdit, 11
//! Oct 2026); TextEdit's autosave writing the new text is the evidence.

use std::time::Duration;

use crate::ax::bindings::{
    ancestry, copy_element_attr, copy_string_attr, set_range_attr, AXUIElementRef,
};
use crate::events::{AxSignal, AxWait};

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

/// The raw `AXDocument` attribute of `element`'s enclosing window, if any.
///
/// # Safety
/// `element` must be a live `AXUIElementRef`.
unsafe fn window_document_url(element: AXUIElementRef) -> Option<String> {
    copy_element_attr(element, "AXWindow")
        .and_then(|window| copy_string_attr(*window, "AXDocument"))
}

/// Whether `element` sits inside a web document container (`AXWebArea` or
/// `AXDocumentWeb`), covering both unlisted browsers and embedded `WKWebView`
/// surfaces inside native apps.
///
/// # Safety
/// `element` must be a live `AXUIElementRef`.
unsafe fn has_web_document_ancestor(element: AXUIElementRef) -> bool {
    for node in ancestry(element, 40) {
        match copy_string_attr(*node, "AXRole").as_deref() {
            Some("AXWebArea" | "AXDocumentWeb") => return true,
            Some("AXWindow" | "AXApplication") | None => return false,
            _ => {}
        }
    }
    false
}

/// Whether `(app_name, bundle_id)` identifies a web browser or Electron app.
///
/// Browsers expose the active tab's URL (including `http://`, `https://`, and
/// local `file://` pages) on `AXWindow`'s `AXDocument`, and neither browsers
/// nor Electron apps use AppKit's `NSDocument` / `NSTextView` autosave model.
fn is_browser_identity(app_name: &str, bundle_id: &str) -> bool {
    let bundle_lower = bundle_id.to_ascii_lowercase();
    let name_lower = app_name.to_ascii_lowercase();
    crate::browser::platform::is_chromium(app_name, bundle_id)
        || bundle_lower.starts_with("com.apple.safari")
        || name_lower == "safari"
        || name_lower.starts_with("safari ")
        || cua_driver_core::browser::BrowserClassification::of(
            &format!("{app_name} {bundle_id}"),
            false,
            &[],
        )
        .product_kind
            == cua_driver_core::browser::BrowserProduct::Firefox
}

/// Whether an accessibility text write on an element belongs to a native
/// `NSDocument` text body that needs a net-zero key edit (`space`, `delete`)
/// to register the edit for autosave.
///
/// Only native `AXTextArea` (`NSTextView`) controls outside web content in a
/// non-browser, non-Electron, non-terminal window backed by a local `file://`
/// `AXDocument` URL qualify. Treating browser windows, embedded web views,
/// terminals, or non-`AXTextArea` controls (such as Chrome's Omnibox, in-page
/// web `<input>` fields, or find bars) as document bodies sends a trailing
/// `space` + `delete`; when background Chrome drops the bare `space` key event,
/// `delete` removes the last character of the written value.
fn needs_document_edit_mark(
    role: Option<&str>,
    ax_document: Option<&str>,
    app_name: &str,
    bundle_id: &str,
    is_electron: bool,
    in_web_area: bool,
) -> bool {
    if role != Some("AXTextArea") {
        return false;
    }
    if in_web_area
        || is_electron
        || is_browser_identity(app_name, bundle_id)
        || crate::terminal::is_terminal_bundle_id(bundle_id)
    {
        return false;
    }
    ax_document.is_some_and(|url| crate::apple_events::file_url_to_path(url).is_some())
}

/// Whether the app's key window (its `AXFocusedWindow`) is the element's
/// window, so pid-routed key events reach this text and not another window.
///
/// # Safety
/// `element` must be a live `AXUIElementRef`.
unsafe fn keys_reach_element_window(pid: i32, element: AXUIElementRef) -> bool {
    let own = element_window_id(element);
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
    let role = copy_string_attr(element, "AXRole");
    if role.as_deref() != Some("AXTextArea") {
        return DocumentEdited::NotADocument;
    }
    let ax_document = window_document_url(element);
    let Some(path) = ax_document
        .as_deref()
        .and_then(crate::apple_events::file_url_to_path)
    else {
        return DocumentEdited::NotADocument;
    };
    let app_name = crate::apps::get_app_name_for_pid(pid).unwrap_or_default();
    let bundle_id = crate::apps::bundle_id_for_pid(pid);
    let bundle_id_str = bundle_id.as_deref().unwrap_or("");
    let in_web_area = has_web_document_ancestor(element);
    if !needs_document_edit_mark(
        role.as_deref(),
        ax_document.as_deref(),
        &app_name,
        bundle_id_str,
        false,
        in_web_area,
    ) || crate::browser::is_electron(pid)
    {
        return DocumentEdited::NotADocument;
    }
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
    let settle = Duration::from_millis(120);
    if crate::input::skylight::activate_without_raise_settled(pid, own, settle).is_none() {
        return DocumentEdited::NotMarked;
    }
    let sent = send_net_zero_edit(pid, element, caret_to_end);
    if let Some(previous) = previous {
        crate::input::skylight::activate_without_raise(pid, previous);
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
    let landed = AxWait::arm(pid, &[AxSignal::Value]);
    if crate::input::keyboard::press_key(pid, "space", &[]).is_err()
        || crate::input::keyboard::press_key(pid, "delete", &[]).is_err()
    {
        return DocumentEdited::NotMarked;
    }
    if net_zero_edit_landed(&landed, NET_ZERO_SETTLE, || {
        copy_string_attr(element, "AXValue") == before
    }) {
        DocumentEdited::Marked
    } else {
        DocumentEdited::NotMarked
    }
}

/// Longest wait for the space and the backspace to land.
const NET_ZERO_SETTLE: Duration = Duration::from_millis(150);

/// Let the two keys land, then check they cancelled out. The text also reads
/// unchanged before the first key lands, so that counts early only once both
/// keys showed: the text moved meanwhile, or the app announced two changes.
fn net_zero_edit_landed(
    landed: &AxWait,
    cap: Duration,
    mut unchanged: impl FnMut() -> bool,
) -> bool {
    let mut moved = false;
    let early = landed.until(cap, |noticed| {
        let same = unchanged();
        moved |= !same;
        (same && (moved || noticed >= 2)).then_some(())
    });
    early.is_some() || unchanged()
}

/// The CGWindowID of the window `element` sits in.
///
/// # Safety
/// `element` must be a live `AXUIElementRef`.
unsafe fn element_window_id(element: AXUIElementRef) -> Option<u32> {
    crate::ax::bindings::ax_get_window_id(*copy_element_attr(element, "AXWindow")?)
}

/// Collapse the selection to the end of the text.
///
/// # Safety
/// `element` must be a live `AXUIElementRef`.
unsafe fn caret_to_end_of(element: AXUIElementRef) {
    let len = copy_string_attr(element, "AXValue")
        .map(|v| v.encode_utf16().count())
        .unwrap_or(0);
    set_range_attr(element, "AXSelectedTextRange", len as isize, 0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_net_zero_edit_counts_only_once_both_keys_landed() {
        let pid = 42;
        let hub = crate::events::AxSignals::new();
        let hour = Duration::from_secs(3600);
        let cap = Duration::from_millis(30);

        // The app announces both changes.
        let wait = hub.arm(pid, &[AxSignal::Value]);
        hub.notify(pid as u32, AxSignal::Value);
        hub.notify(pid as u32, AxSignal::Value);
        assert!(net_zero_edit_landed(&wait, hour, || true));

        // The space is seen, then the backspace.
        let wait = hub.arm(pid, &[AxSignal::Value]);
        let mut reads = [true, false, true].into_iter();
        assert!(net_zero_edit_landed(&wait, hour, || reads.next().unwrap()));

        // One notice may be the space alone, and silence proves nothing: the
        // unchanged text counts only at the cap.
        for notices in 0..2 {
            let wait = hub.arm(pid, &[AxSignal::Value]);
            (0..notices).for_each(|_| hub.notify(pid as u32, AxSignal::Value));
            let start = std::time::Instant::now();
            assert!(net_zero_edit_landed(&wait, cap, || true));
            assert!(start.elapsed() >= cap);
        }

        // Text that stays moved is not a net-zero edit.
        let wait = hub.arm(pid, &[AxSignal::Value]);
        assert!(!net_zero_edit_landed(&wait, cap, || false));
    }

    #[test]
    fn native_file_document_text_area_is_marked() {
        assert!(needs_document_edit_mark(
            Some("AXTextArea"),
            Some("file:///tmp/notes.txt"),
            "TextEdit",
            "com.apple.TextEdit",
            false,
            false,
        ));
        assert!(needs_document_edit_mark(
            Some("AXTextArea"),
            Some("file:///tmp/my%20draft.rtf"),
            "TextEdit",
            "com.apple.TextEdit",
            false,
            false,
        ));
    }

    #[test]
    fn document_packages_remain_marked() {
        // macOS bundle documents (.rtfd, .pages) are directories on disk with
        // file:// AXDocument URLs and must not be filtered out.
        assert!(needs_document_edit_mark(
            Some("AXTextArea"),
            Some("file:///tmp/rich_note.rtfd/"),
            "TextEdit",
            "com.apple.TextEdit",
            false,
            false,
        ));
        assert!(needs_document_edit_mark(
            Some("AXTextArea"),
            Some("file:///tmp/report.pages"),
            "Pages",
            "com.apple.iWork.Pages",
            false,
            false,
        ));
    }

    #[test]
    fn chrome_web_fields_and_omnibox_are_not_marked_as_documents() {
        // Issue #10308: Chrome exposes the active tab's URL as AXDocument on
        // AXWindow. Neither in-page web fields nor the Omnibox are NSDocument
        // text bodies, so sending space + delete drops the last character when
        // background Chrome ignores the bare space key event.
        assert!(!needs_document_edit_mark(
            Some("AXTextField"),
            Some("https://mail.google.com/mail/u/0/#inbox"),
            "Google Chrome",
            "com.google.Chrome",
            false,
            true,
        ));
        assert!(!needs_document_edit_mark(
            Some("AXTextArea"),
            Some("https://mail.google.com/mail/u/0/#inbox"),
            "Google Chrome",
            "com.google.Chrome",
            false,
            true,
        ));
        assert!(!needs_document_edit_mark(
            Some("AXTextField"),
            Some("http://127.0.0.1:8080/"),
            "Google Chrome",
            "com.google.Chrome",
            false,
            false,
        ));
    }

    #[test]
    fn browsers_and_electron_are_skipped_even_for_file_urls() {
        for (app_name, bundle_id, is_electron) in [
            ("Google Chrome", "com.google.Chrome", false),
            ("Chromium", "org.chromium.Chromium", false),
            ("Microsoft Edge", "com.microsoft.edgemac", false),
            ("Brave Browser", "com.brave.Browser", false),
            ("Arc", "company.thebrowser.Browser", false),
            ("Dia", "company.thebrowser.dia", false),
            ("Helium", "net.imput.helium", false),
            ("Safari", "com.apple.Safari", false),
            (
                "Safari Technology Preview",
                "com.apple.SafariTechnologyPreview",
                false,
            ),
            ("Safari Technology Preview", "", false),
            ("Firefox", "org.mozilla.firefox", false),
            ("Code", "com.microsoft.VSCode", true),
        ] {
            assert!(
                !needs_document_edit_mark(
                    Some("AXTextArea"),
                    Some("file:///tmp/page.html"),
                    app_name,
                    bundle_id,
                    is_electron,
                    false,
                ),
                "{app_name} ({bundle_id}) must not receive net-zero document key edits"
            );
        }
    }

    #[test]
    fn web_area_ancestry_blocks_unlisted_browsers_and_embedded_webviews() {
        assert!(!needs_document_edit_mark(
            Some("AXTextArea"),
            Some("file:///tmp/preview.html"),
            "Orion",
            "com.kagi.kagimacOS",
            false,
            true,
        ));
        assert!(!needs_document_edit_mark(
            Some("AXTextArea"),
            Some("file:///tmp/doc.md"),
            "NativeMarkdownApp",
            "com.example.NativeMarkdownApp",
            false,
            true,
        ));
    }

    #[test]
    fn terminal_windows_with_working_directory_document_urls_are_skipped() {
        for (app_name, bundle_id) in [
            ("Terminal", "com.apple.Terminal"),
            ("iTerm2", "com.googlecode.iterm2"),
            ("Ghostty", "com.mitchellh.ghostty"),
        ] {
            assert!(
                !needs_document_edit_mark(
                    Some("AXTextArea"),
                    Some("file:///tmp/project/"),
                    app_name,
                    bundle_id,
                    false,
                    false,
                ),
                "{app_name} ({bundle_id}) must not receive net-zero document key edits"
            );
        }
    }

    #[test]
    fn non_text_area_controls_in_document_windows_are_not_marked() {
        for role in [
            Some("AXTextField"),
            Some("AXSearchField"),
            Some("AXSecureTextField"),
            Some("AXComboBox"),
            Some("AXSlider"),
            None,
        ] {
            assert!(
                !needs_document_edit_mark(
                    role,
                    Some("file:///tmp/notes.txt"),
                    "TextEdit",
                    "com.apple.TextEdit",
                    false,
                    false,
                ),
                "role {role:?} is not an NSTextView document body"
            );
        }
    }

    #[test]
    fn non_file_ax_document_urls_are_not_marked() {
        for url in [
            None,
            Some(""),
            Some("https://example.com/doc"),
            Some("http://localhost:3000/"),
            Some("chrome://settings"),
            Some("about:blank"),
        ] {
            assert!(
                !needs_document_edit_mark(
                    Some("AXTextArea"),
                    url,
                    "CustomApp",
                    "com.example.CustomApp",
                    false,
                    false,
                ),
                "AXDocument {url:?} is not a local file:// document"
            );
        }
    }
}
