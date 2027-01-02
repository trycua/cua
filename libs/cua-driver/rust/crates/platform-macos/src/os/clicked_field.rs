// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What a click or an x,y meant, for the keys and text that follow. Neither an accessibility press
//! nor a mouse event need move the keyboard focus, so the focused field can still be the one from
//! before, such as a browser's address bar. Input is refused while the focus is known to be
//! elsewhere. What can't be told is sent and reported unverified.

use super::{pixel_focus::focused_element_holds_point, text::MAX_WEB_AREA_DEPTH};
use crate::{
    ax::{
        bindings::{
            ancestry, copy_bool_attr, copy_string_attr, element_at_screen_position,
            focused_element_of_pid, is_self_or_ancestor, AXUIElementRef, Ax,
        },
        exact_target::element_window_id,
        snapshot::RetainedElement,
    },
    element_effect::is_text_entry_role,
    input::{ax_actions, keyboard::canonical_key_name},
    windows::PanelRoute,
};
use cua_driver_core::os::{Refusal, RefusalCode};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

/// How long the field may take to get the focus once asked.
const FOCUS_TIMEOUT: Duration = Duration::from_millis(200);

/// Most ancestors between the text under a point and the field that holds it.
const MAX_FIELD_DEPTH: usize = 6;

/// Where the keyboard focus is, seen from what was clicked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Focus {
    /// There.
    Held,
    /// On an element that took it since the click.
    Moved,
    /// The app does not say.
    Unknown,
    /// Elsewhere, where the click did not put it.
    Astray,
}

/// What accessibility says about the focus.
#[derive(Clone, Copy, Debug, Default)]
struct Seen {
    /// It is at what was clicked.
    inside: bool,
    /// It is in another window.
    other_window: bool,
    /// It is in the clicked page's window, but outside the page.
    outside_page: bool,
    /// The clicked field reports the focus as its own, and nothing contradicts it.
    reports_focus: bool,
    /// The app names the control that has the focus, not only a container.
    exact: bool,
    /// It had the focus before the click.
    unmoved: bool,
    /// Keys to the focused control can't be meant for what was clicked.
    apart: bool,
}

fn judge(seen: Seen) -> Focus {
    if seen.inside {
        Focus::Held
    } else if seen.other_window || seen.outside_page {
        Focus::Astray
    } else if seen.reports_focus {
        Focus::Held
    } else if !seen.exact {
        Focus::Unknown
    } else if !seen.unmoved {
        Focus::Moved
    } else if seen.apart {
        Focus::Astray
    } else {
        Focus::Unknown
    }
}

/// The element and its ancestors, and the outermost page among them. Only a page nests so deep
/// that the walk is cut short, and the last element then stands for it.
unsafe fn page_of(element: AXUIElementRef) -> (Vec<Ax>, Option<Ax>) {
    let chain: Vec<Ax> = ancestry(element, MAX_WEB_AREA_DEPTH).collect();
    let page = if chain.len() == MAX_WEB_AREA_DEPTH {
        chain.last()
    } else {
        let is_page = |node: &&Ax| role_of(node) == "AXWebArea";
        chain.iter().rev().find(is_page)
    };
    let page = page.cloned();
    (chain, page)
}

fn role_of(element: &Ax) -> String {
    unsafe { copy_string_attr(**element, "AXRole") }.unwrap_or_default()
}

/// Apps name a container when they don't say which control inside it has the focus.
fn is_container_role(role: &str) -> bool {
    matches!(
        role,
        "" | "AXApplication"
            | "AXWindow"
            | "AXSheet"
            | "AXGroup"
            | "AXScrollArea"
            | "AXSplitGroup"
            | "AXTabGroup"
            | "AXLayoutArea"
            | "AXUnknown"
    )
}

/// Whether an element of this role takes typed text. A page's number field is an incrementor.
pub(crate) fn takes_text(role: &str, web: bool) -> bool {
    is_text_entry_role(role) || (web && role == "AXIncrementor")
}

/// Whether `focused` is a control in the window of `element`'s page, but not of that page. A window
/// that can't be read counts as the same one.
unsafe fn is_off_page(focused: &Ax, element: AXUIElementRef, window: Option<u32>) -> bool {
    let (chain, page) = page_of(element);
    if chain.contains(focused) {
        return false;
    }
    let other = page_of(**focused).1;
    let apart = match (&page, &other) {
        (_, None) => !is_container_role(&role_of(focused)),
        (Some(page), Some(other)) => page != other,
        // The clicked page is gone.
        (None, Some(_)) => false,
    };
    // A dialog over the page is a window of its own and may take the focus.
    let own = |element| element_window_id(element).map(|found| found.own);
    apart
        && own(**focused).is_none_or(|found| {
            window == Some(found) || own(element).is_none_or(|window| window == found)
        })
}

/// Whether `focused`, the app's focused element, disproves that `element` has the focus although
/// its own `AXFocused` says so. A page keeps its focused field while another part of the window has
/// the keyboard.
///
/// # Safety
/// `element` must be a live `AXUIElementRef`.
pub(crate) unsafe fn focus_is_off_page(focused: &Ax, element: AXUIElementRef) -> bool {
    page_of(element).1.is_some() && is_off_page(focused, element, None)
}

/// Whether the app's focused element disproves that `element` has the focus.
pub(crate) fn app_focus_is_off_page(pid: i32, element: usize) -> bool {
    focused_element_of_pid(pid)
        .is_some_and(|focused| unsafe { focus_is_off_page(&focused, element as AXUIElementRef) })
}

/// The field at a screen point, or else what is there; whether it takes text; whether it is part
/// of a page.
fn field_at(pid: i32, window: Option<u32>, (x, y): (f64, f64)) -> Option<(Ax, bool, bool)> {
    let hit = element_at_screen_position(pid, x, y)?;
    unsafe {
        // The hit-test can return the element of a sibling window.
        if let Some((window, found)) = window.zip(element_window_id(*hit)) {
            if !found.is(window) {
                return None;
            }
        }
        let (chain, page) = page_of(*hit);
        let web = page.is_some();
        let is_field = |node: &&Ax| takes_text(&role_of(node), web);
        let field = chain.iter().take(MAX_FIELD_DEPTH).find(is_field).cloned();
        let takes_text = field.is_some();
        Some((field.unwrap_or(hit), takes_text, web))
    }
}

/// What a left click, or the x,y of a typing call, was aimed at.
#[derive(Debug)]
pub(crate) struct ClickedField {
    /// Nothing may be known at a point.
    element: Option<RetainedElement>,
    /// The element takes text.
    takes_text: bool,
    web: bool,
    /// The x,y of a typing call, in window pixels.
    point: Option<(f64, f64)>,
    /// What had the focus before.
    before: Option<Ax>,
}

impl ClickedField {
    /// Read right before a click on an element.
    pub(crate) fn before_click(
        pid: i32,
        element: &RetainedElement,
        takes_text: bool,
        web: bool,
    ) -> Self {
        Self {
            element: Some(element.clone()),
            takes_text,
            web,
            point: None,
            before: focused_element_of_pid(pid),
        }
    }

    /// Read right before a click at a screen point. `None` when that says nothing about the text
    /// that follows: a native button leaves it where it was.
    pub(crate) fn before_click_at(
        pid: i32,
        window: Option<u32>,
        screen: (f64, f64),
    ) -> Option<Self> {
        let (element, takes_text, web) = field_at(pid, window, screen)?;
        (takes_text || web).then(|| {
            let element = unsafe { RetainedElement::retain(*element as usize) };
            Self::before_click(pid, &element, takes_text, web)
        })
    }

    /// Read right before the focus click of a typing call, at `point` in window pixels.
    pub(crate) fn before_typing_at(
        pid: i32,
        window: Option<u32>,
        point: (f64, f64),
        screen: Option<(f64, f64)>,
    ) -> Self {
        let found = screen.and_then(|screen| field_at(pid, window, screen));
        let (takes_text, web) = found
            .as_ref()
            .map_or((false, false), |(_, takes_text, web)| (*takes_text, *web));
        Self {
            element: found
                .map(|(element, ..)| unsafe { RetainedElement::retain(*element as usize) }),
            takes_text,
            web,
            point: Some(point),
            before: focused_element_of_pid(pid),
        }
    }

    fn ax(&self) -> Option<&Ax> {
        self.element.as_ref().and_then(RetainedElement::ax)
    }

    /// The field, when the click was on one.
    pub(crate) fn field(&self) -> Option<&RetainedElement> {
        self.element.as_ref().filter(|_| self.takes_text)
    }

    /// Whether a read-back while the focus is there shows text in what was meant. A click on
    /// another part of a page names no field.
    pub(crate) fn is_met_by(&self, focus: Focus) -> bool {
        focus == Focus::Held || (!self.takes_text && self.point.is_none())
    }

    pub(crate) fn focus(&self, pid: i32, window: Option<u32>) -> Focus {
        self.read(pid, window).0
    }

    /// The element that gets the keys, or `None` while that is known to be a wrong one.
    pub(crate) fn receiver(&self, pid: i32, window: Option<u32>) -> Option<Ax> {
        let (focus, focused) = self.read(pid, window);
        match (focus, self.field().and_then(RetainedElement::ax)) {
            (Focus::Astray, _) => None,
            // The field says itself that it has the focus.
            (Focus::Held, Some(field)) => focused
                .filter(|at| unsafe { is_self_or_ancestor(**at, **field) })
                .or_else(|| Some(field.clone())),
            _ => focused,
        }
    }

    fn read(&self, pid: i32, window: Option<u32>) -> (Focus, Option<Ax>) {
        let focused = focused_element_of_pid(pid);
        let seen = unsafe { self.see(pid, window, focused.as_ref()) };
        (judge(seen), focused)
    }

    unsafe fn see(&self, pid: i32, window: Option<u32>, focused: Option<&Ax>) -> Seen {
        let field = self.field().and_then(RetainedElement::ax);
        let claims =
            || field.is_some_and(|field| copy_bool_attr(**field, "AXFocused") == Some(true));
        let Some(at) = focused else {
            return Seen {
                reports_focus: claims(),
                ..Seen::default()
            };
        };
        let found = element_window_id(**at);
        if window.is_some_and(|window| found.is_some_and(|found| !found.is(window))) {
            return Seen {
                other_window: true,
                ..Seen::default()
            };
        }
        // A point can hit the whole page or window, which proves nothing about what is inside it.
        let whole = self.point.is_some() && !self.takes_text;
        let element = self.ax();
        let inside = element.is_some_and(|element| !whole && is_self_or_ancestor(**at, **element))
            || self
                .point
                .is_some_and(|point| focused_element_holds_point(pid, window, point, false));
        if inside {
            return Seen {
                inside,
                ..Seen::default()
            };
        }
        let role = role_of(at);
        let outside_page =
            self.web && element.is_some_and(|element| is_off_page(at, **element, window));
        let around = || {
            element.is_some_and(|element| {
                ancestry(**element, MAX_WEB_AREA_DEPTH).any(|node| node == *at)
            })
        };
        Seen {
            outside_page,
            reports_focus: !outside_page && claims(),
            exact: !is_container_role(&role) && !around(),
            unmoved: self.before.as_ref() == Some(at),
            // A page may take the keys for a canvas in a field of its own.
            apart: self.takes_text
                || (self.point.is_some() && !self.web && takes_text(&role, false)),
            ..Seen::default()
        }
    }

    /// Prove right before the keys that they don't go to a wrong control, asking the field to take
    /// the focus when it is elsewhere. Nothing may be sent after a refusal. Blocks.
    pub(crate) fn settle(&self, pid: i32, window: Option<u32>) -> Result<Focus, Refusal> {
        let mut focus = self.focus(pid, window);
        if focus != Focus::Astray {
            return Ok(focus);
        }
        // A sheet that the Open and Save Panel Service draws has its focus in that process.
        if PanelRoute::find(pid, window, true).is_some() {
            return Ok(Focus::Unknown);
        }
        // A focus click can take effect a moment later.
        ax_actions::watch_window(pid, window.unwrap_or_default());
        ax_actions::wait_for_ax(Instant::now() + FOCUS_TIMEOUT, || {
            if let Some(field) = self.field() {
                let _ = ax_actions::focus_element(field.as_ptr());
            }
            focus = self.focus(pid, window);
            (focus == Focus::Held).then_some(())
        });
        // A field that was asked and did not take the focus is not where the keys go.
        let refused = match focus {
            Focus::Held | Focus::Unknown => false,
            Focus::Moved => self.takes_text,
            Focus::Astray => true,
        };
        if refused {
            return Err(self.refusal(pid, window));
        }
        Ok(focus)
    }

    /// No other way to type is named: each proves the focus alike.
    fn refusal(&self, pid: i32, window: Option<u32>) -> Refusal {
        let detail = if self.web {
            "the keyboard focus is not in the page's field that was clicked, so nothing was sent; \
             read the window, and write the field with set_value or the browser tools"
        } else {
            "the keyboard focus is on another control than the one clicked, so nothing was sent; \
             read the window, and write the field with set_value"
        };
        Refusal::new(RefusalCode::OperationFailed, detail)
            .reason("target_focus_unconfirmed")
            .target(pid as u32, window.map(u64::from))
    }
}

/// How a key that names no target relates to the clicked field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyUse {
    /// It edits the field, which stays the one meant.
    Edits,
    /// It acts on the field and can move the focus on.
    Leaves,
    /// It is for the app, whatever has the focus, and can move the focus.
    App,
}

impl KeyUse {
    pub(crate) fn of(key: &str, modifiers: &[String]) -> Self {
        let key = canonical_key_name(key);
        let command = modifiers.iter().any(|modifier| {
            !matches!(
                modifier.to_ascii_lowercase().as_str(),
                "shift" | "option" | "alt"
            )
        });
        let function = key
            .strip_prefix('f')
            .is_some_and(|number| number.parse::<u8>().is_ok());
        match key.as_str() {
            "return" | "enter" => Self::Leaves,
            "escape" | "esc" => Self::App,
            _ if function => Self::App,
            "tab" if !command => Self::Leaves,
            "a" | "c" | "v" | "x" | "y" | "z" | "left" | "right" | "up" | "down" | "home"
            | "end" | "delete" | "backspace" | "forward_delete" => Self::Edits,
            _ if command => Self::App,
            _ => Self::Edits,
        }
    }
}

struct Remembered {
    session: Option<String>,
    pid: i32,
    window: u32,
    field: Arc<ClickedField>,
}

impl Remembered {
    fn is(&self, session: Option<&str>, pid: i32, window: Option<u32>) -> bool {
        self.session.as_deref() == session
            && self.pid == pid
            && window.is_none_or(|window| self.window == window)
    }
}

/// The field each session clicked last in a window.
#[derive(Default)]
pub(crate) struct ClickedFields(Mutex<VecDeque<Remembered>>);

/// Each entry keeps accessibility elements alive, so old ones go.
const MOST_REMEMBERED: usize = 64;

impl ClickedFields {
    fn entries(&self) -> std::sync::MutexGuard<'_, VecDeque<Remembered>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn get(
        &self,
        session: Option<&str>,
        pid: i32,
        window: Option<u32>,
    ) -> Option<Arc<ClickedField>> {
        let window = Some(window?);
        let entries = self.entries();
        let found = entries.iter().find(|entry| entry.is(session, pid, window));
        found.map(|entry| entry.field.clone())
    }

    /// A click went out: on `field`, or on something that says nothing about what is typed next.
    pub(crate) fn clicked(
        &self,
        session: Option<&str>,
        pid: i32,
        window: Option<u32>,
        field: Option<Arc<ClickedField>>,
    ) {
        let mut entries = self.entries();
        entries.retain(|entry| !entry.is(session, pid, window));
        if let Some((window, field)) = window.zip(field) {
            entries.truncate(MOST_REMEMBERED - 1);
            entries.push_front(Remembered {
                session: session.map(str::to_owned),
                pid,
                window,
                field,
            });
        }
    }

    /// Input went to `element`, or to another place without one.
    pub(crate) fn addressed(
        &self,
        session: Option<&str>,
        pid: i32,
        window: Option<u32>,
        element: Option<&RetainedElement>,
    ) {
        let element = element.and_then(RetainedElement::ax);
        self.entries().retain(|entry| {
            !entry.is(session, pid, window) || (element.is_some() && entry.field.ax() == element)
        });
    }

    /// Real pointer or key input can move the focus of any window.
    pub(crate) fn screen_used(&self, session: Option<&str>) {
        self.entries()
            .retain(|entry| entry.session.as_deref() != session);
    }

    /// A menu command can move the focus for every session.
    pub(crate) fn window_changed(&self, pid: i32, window: u32) {
        self.entries()
            .retain(|entry| entry.pid != pid || entry.window != window);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(change: fn(&mut Seen)) -> Focus {
        // A field was clicked, and another control has the focus.
        let mut seen = Seen {
            exact: true,
            apart: true,
            ..Seen::default()
        };
        change(&mut seen);
        judge(seen)
    }

    #[test]
    fn keys_are_refused_only_while_the_focus_is_known_to_be_elsewhere() {
        assert_eq!(seen(|seen| seen.inside = true), Focus::Held);
        assert_eq!(seen(|seen| seen.reports_focus = true), Focus::Held);
        assert_eq!(seen(|_| {}), Focus::Moved);
        assert_eq!(seen(|seen| seen.unmoved = true), Focus::Astray);
        assert_eq!(seen(|seen| seen.other_window = true), Focus::Astray);
        // The address bar, or docked developer tools.
        let outside = seen(|seen| {
            seen.outside_page = true;
            seen.reports_focus = true;
        });
        assert_eq!(outside, Focus::Astray);
        // An app that names no focused control, or only its window, still gets the text.
        assert_eq!(judge(Seen::default()), Focus::Unknown);
        let window = seen(|seen| {
            seen.exact = false;
            seen.unmoved = true;
        });
        assert_eq!(window, Focus::Unknown);
        // A canvas in a page whose keys go to a hidden field.
        let canvas = seen(|seen| {
            seen.apart = false;
            seen.unmoved = true;
        });
        assert_eq!(canvas, Focus::Unknown);
    }

    #[test]
    fn only_the_focus_on_the_field_or_point_lets_a_read_back_confirm() {
        let app = Ax::app(1).unwrap();
        let clicked = field(&app);
        assert!(clicked.is_met_by(Focus::Held));
        assert!(!clicked.is_met_by(Focus::Moved) && !clicked.is_met_by(Focus::Unknown));
        let at = ClickedField::before_typing_at(-1, Some(7), (1.0, 1.0), None);
        assert!(!at.is_met_by(Focus::Unknown));
    }

    #[test]
    fn a_container_does_not_disprove_a_fields_own_focus() {
        for role in ["AXWindow", "AXGroup", "AXScrollArea", ""] {
            assert!(is_container_role(role), "{role}");
        }
        for role in ["AXTextField", "AXTextArea", "AXComboBox", "AXButton"] {
            assert!(!is_container_role(role), "{role}");
        }
    }

    #[test]
    fn only_keys_for_the_app_skip_the_clicked_field() {
        for (modifiers, key, expected) in [
            (&[][..], "x", KeyUse::Edits),
            (&[], "f", KeyUse::Edits),
            (&["shift"], "left", KeyUse::Edits),
            (&["option"], "l", KeyUse::Edits),
            (&["cmd"], "a", KeyUse::Edits),
            (&["cmd"], "V", KeyUse::Edits),
            (&[], "return", KeyUse::Leaves),
            (&["cmd"], "return", KeyUse::Leaves),
            (&["shift"], "tab", KeyUse::Leaves),
            (&["ctrl"], "tab", KeyUse::App),
            (&["cmd"], "l", KeyUse::App),
            (&["cmd"], "t", KeyUse::App),
            (&[], "escape", KeyUse::App),
            (&[], "f6", KeyUse::App),
        ] {
            let modifiers: Vec<String> = modifiers.iter().map(|m| m.to_string()).collect();
            assert_eq!(KeyUse::of(key, &modifiers), expected, "{modifiers:?} {key}");
        }
    }

    fn field(ax: &Ax) -> Arc<ClickedField> {
        let element = unsafe { RetainedElement::retain(**ax as usize) };
        ClickedField::before_click(-1, &element, true, false).into()
    }

    #[test]
    fn the_last_click_of_a_session_in_a_window_counts() {
        let fields = ClickedFields::default();
        let (one, two) = (Ax::app(1).unwrap(), Ax::app(2).unwrap());
        let (first, second) = (field(&one), field(&two));
        fields.clicked(Some("a"), 7, Some(1), Some(first.clone()));
        fields.clicked(Some("b"), 7, Some(1), Some(second.clone()));
        let is = |session, window, expected: Option<&Arc<ClickedField>>| {
            let found = fields.get(Some(session), 7, window);
            match (&found, expected) {
                (Some(found), Some(expected)) => Arc::ptr_eq(found, expected),
                (None, None) => true,
                _ => false,
            }
        };
        assert!(is("a", Some(1), Some(&first)) && is("b", Some(1), Some(&second)));
        assert!(is("a", Some(2), None) && is("a", None, None));

        fields.clicked(Some("a"), 7, Some(1), Some(second.clone()));
        assert!(is("a", Some(1), Some(&second)));
        // Another kind of click says nothing about the next text.
        fields.clicked(Some("a"), 7, Some(1), None);
        assert!(is("a", Some(1), None) && is("b", Some(1), Some(&second)));

        // Input to the field itself keeps it; to any other place drops it.
        let named = |ax: &Ax| unsafe { RetainedElement::retain(**ax as usize) };
        fields.addressed(Some("b"), 7, Some(1), Some(&named(&two)));
        assert!(is("b", Some(1), Some(&second)));
        fields.addressed(Some("b"), 7, Some(1), Some(&named(&one)));
        assert!(is("b", Some(1), None));

        fields.clicked(Some("a"), 7, Some(1), Some(first.clone()));
        fields.window_changed(7, 1);
        assert!(is("a", Some(1), None));
    }

    #[test]
    fn old_clicks_are_forgotten() {
        let fields = ClickedFields::default();
        let app = Ax::app(1).unwrap();
        for window in 0..=MOST_REMEMBERED as u32 {
            fields.clicked(None, 7, Some(window), Some(field(&app)));
        }
        assert!(fields.get(None, 7, Some(0)).is_none());
        assert!(fields.get(None, 7, Some(1)).is_some());
        assert_eq!(fields.entries().len(), MOST_REMEMBERED);
    }

    /// Java, Tk and some terminals report no focus at all.
    #[test]
    fn an_app_without_a_focus_still_gets_unnamed_text() {
        let app = Ax::app(1).unwrap();
        assert_eq!(field(&app).settle(-1, Some(7)).unwrap(), Focus::Unknown);
        let at = ClickedField::before_typing_at(-1, Some(7), (1.0, 1.0), None);
        assert_eq!(at.settle(-1, Some(7)).unwrap(), Focus::Unknown);
    }
}
