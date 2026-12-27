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
//! After an AX write that changed the text of a document window (one with an
//! `AXDocument` URL), this sends one net-zero edit as key events (a space and
//! a backspace), which registers the change with the document without
//! changing its content, and checks that the text did not move. There is no
//! accessibility readback of the edited state: `AXEdited` on the close button
//! stays false for autosave-in-place documents even after a typed edit (VM
//! check, TextEdit, 11 Oct 2026); TextEdit's autosave writing the new text is
//! the evidence.

use std::time::Duration;

use crate::ax::bindings::{copy_element_attr, copy_string_attr, set_range_attr, AXUIElementRef};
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

/// Whether `element` sits in a document window (its window has an
/// `AXDocument` URL).
///
/// # Safety
/// `element` must be a live `AXUIElementRef`.
unsafe fn in_document_window(element: AXUIElementRef) -> bool {
    copy_element_attr(element, "AXWindow")
        .and_then(|window| copy_string_attr(*window, "AXDocument"))
        .is_some_and(|url| !url.is_empty())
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
    if !in_document_window(element) {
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
    let Some(path) = document_path(element) else {
        return DocumentEdited::NotMarked;
    };
    let Some(bundle_id) = crate::apps::bundle_id_for_pid(pid) else {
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

/// The file behind the element's document window.
///
/// # Safety
/// `element` must be a live `AXUIElementRef`.
unsafe fn document_path(element: AXUIElementRef) -> Option<std::path::PathBuf> {
    let window = copy_element_attr(element, "AXWindow")?;
    crate::apple_events::file_url_to_path(&copy_string_attr(*window, "AXDocument")?)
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
}
