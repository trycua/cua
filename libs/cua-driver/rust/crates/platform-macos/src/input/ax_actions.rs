// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! AX action dispatch — the preferred click/interaction path for indexed elements.

use crate::ax::bindings::*;
use crate::windows::{new_menu_windows, new_menu_windows_within};
use cua_driver_core::{
    action_record::EvidenceKind,
    desktop_state::{desktop, DesktopState, Dispatch, Window},
    os::{DeliveryOutcome, Refusal, RefusalCode},
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// The AXObserver is passive. A menu may disappear before AXPress returns,
/// so subscribe while the target is still live.
pub(crate) fn watch_window(pid: i32, id: u32) {
    if pid > 0 {
        crate::events::watch(Window {
            pid: pid as u32,
            id: id.into(),
        });
    }
}

/// A notice only asks for another native read. Sample the epoch first so a
/// menu or focus change racing that read cannot be missed. Paint and cursor
/// traffic must not turn a silent application's AX reads into a busy loop.
pub(crate) fn wait_for_ax<T>(deadline: Instant, read: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Dispatch::current().limit(deadline);
    read_on_change(desktop(), read, |epoch, gap| {
        let now = Instant::now();
        (now < deadline).then(|| changed(desktop(), epoch, deadline.min(now + gap)))
    })
}

fn changed(state: &DesktopState, epoch: u64, until: Instant) -> bool {
    state
        .until(until, |view| (view.epoch != epoch).then_some(()))
        .is_some()
}

fn read_on_change<T>(
    state: &DesktopState,
    mut read: impl FnMut() -> Option<T>,
    mut park: impl FnMut(u64, Duration) -> Option<bool>,
) -> Option<T> {
    // AppKit can move the first responder or change a popup's value without
    // another structural notification. Back off between such silent reads.
    const FIRST: Duration = Duration::from_millis(5);
    let mut gap = FIRST;
    loop {
        let view = state.snapshot();
        if let Some(answer) = read() {
            return Some(answer);
        }
        // A close can precede the value change by one run-loop turn. After
        // a notice, start the short backoff again. With no feed, cap it at
        // about one frame.
        let notified = park(view.epoch, gap)?;
        let cap = Duration::from_millis(if view.connected { 40 } else { 16 });
        gap = if notified { FIRST } else { (gap * 2).min(cap) };
    }
}

/// AppKit can replace the first responder immediately after the first
/// successful read. A notice from this app permits two matching AX reads.
/// Otherwise require the focus to hold, including across unrelated events.
pub(crate) fn wait_for_focus(
    cap: Duration,
    hold: Duration,
    notice: Option<&crate::events::AxWait<'_>>,
    mut focused: impl FnMut() -> bool,
) -> bool {
    let mut since = None;
    wait_for_ax(Instant::now() + cap, || {
        if !focused() {
            since = None;
            return None;
        }
        if since.get_or_insert_with(Instant::now).elapsed() >= hold {
            return Some(());
        }
        if notice.is_some_and(|wait| wait.arrived(Duration::ZERO)) {
            if focused() {
                return Some(());
            }
            since = None;
        }
        None
    })
    .is_some()
}

const MENU_COMMIT: Duration = Duration::from_millis(600);

/// A leaf command dismisses its menu. A popup additionally commits the
/// choice to its button, sometimes *after* AXMenuClosed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MenuCommit {
    Unconfirmed,
    Opened,
    Closed,
    Selected,
    /// The popup shows the choice, but its menu would not close.
    LeftOpen,
}

pub(crate) const MENU_LEFT_OPEN: &str =
    "the popup's menu is still open, so the app may not have applied the choice; \
     read the window again and close the menu";

impl MenuCommit {
    pub(crate) fn confirm(self, sent: DeliveryOutcome) -> DeliveryOutcome {
        match self {
            Self::Opened => sent.verified(EvidenceKind::AccessibilityReadback, ""),
            Self::Selected => sent.verified(
                EvidenceKind::AccessibilityReadback,
                "the popup shows the chosen item",
            ),
            Self::LeftOpen => sent.note(MENU_LEFT_OPEN),
            Self::Closed | Self::Unconfirmed => sent,
        }
    }
}

/// WindowServer can remove the menu before its AX child disappears. A
/// highlighted item is not evidence that the popup committed the selection.
fn menu_commit(
    open_windows: Option<usize>,
    wanted: Option<&str>,
    menu_open: impl FnOnce() -> Option<bool>,
    shown: impl FnOnce() -> Option<String>,
) -> Option<MenuCommit> {
    if open_windows? != 0 || menu_open()? {
        return None;
    }
    let Some(title) = wanted.filter(|name| !name.trim().is_empty()) else {
        return Some(MenuCommit::Closed);
    };
    shows_item(&shown()?, title).then_some(MenuCommit::Selected)
}

/// Whether a popup shows the choice while its menu is still on screen. AppKit
/// closes a menu before its popup shows the choice. Chromium lists a
/// `<select>`'s options in the page as well as in its native menu: a press on
/// one of the page's changes the selection and leaves that menu open, and the
/// page gets its `change` event only when the menu closes.
fn choice_left_open(
    open_windows: Option<usize>,
    wanted: &str,
    menu_open: impl FnOnce() -> Option<bool>,
    shown: impl FnOnce() -> Option<String>,
) -> bool {
    open_windows.is_some_and(|open| open > 0)
        && menu_open() == Some(true)
        && !wanted.trim().is_empty()
        && shown().is_some_and(|shown| shows_item(&shown, wanted))
}

/// Close the menu of a choice that did not commit by itself, then check it
/// again. A menu whose popup does not show the choice is never dismissed:
/// that could cancel the choice.
fn finish_popup_choice(
    committed: Option<MenuCommit>,
    left_open: impl Fn() -> bool,
    dismiss: impl FnOnce(),
    recheck: impl FnOnce() -> Option<MenuCommit>,
) -> Option<MenuCommit> {
    if committed.is_some() || !left_open() {
        return committed;
    }
    dismiss();
    recheck().or_else(|| left_open().then_some(MenuCommit::LeftOpen))
}

fn native_menu<T>(
    web: bool,
    parent: impl FnOnce() -> Option<T>,
    role: impl FnOnce(&T) -> Option<String>,
) -> Option<T> {
    if web {
        return None;
    }
    parent().filter(|el| role(el).as_deref() == Some("AXMenu"))
}

fn menu_parent(item: &Ax, web: bool) -> Option<Ax> {
    native_menu(
        web,
        || unsafe { copy_element_attr(**item, "AXParent") },
        |el| unsafe { copy_string_attr(**el, "AXRole") },
    )
}

/// Whether `ax_action` on `role` opens a menu that belongs to the element. A menu bar item keeps
/// its menu in the tree while closed, and a context menu belongs to no element.
pub(crate) fn opens_menu(ax_action: &str, role: &str) -> bool {
    matches!(ax_action, "AXPress" | "AXShowMenu")
        && matches!(role, "AXMenuButton" | "AXPopUpButton")
}

/// What must finish after an accessibility action. Keep the owner and title across
/// dispatch: AppKit destroys the AXMenuItem when it dismisses the menu.
pub(crate) enum AfterPress<'a> {
    /// An ordinary action, a web control or a press that opens another level.
    Immediate,
    /// The button must expose its menu before the next snapshot.
    Opening,
    /// Menus that were already present before this path are unrelated.
    Command { menu: Option<Ax>, before: &'a [u32] },
    Popup {
        owner: Ax,
        title: String,
        before: &'a [u32],
        opening: Option<OpeningPress>,
    },
}

impl<'a> AfterPress<'a> {
    /// Commands can be invoked directly, even from a closed menu bar.
    pub(crate) fn command(item: &Ax, before: &'a [u32]) -> Self {
        Self::Command {
            menu: menu_parent(item, false),
            before,
        }
    }

    /// A page's ARIA menu item has no native dismissal to await. A native
    /// submenu trigger opens another level and does not dismiss its parent.
    pub(crate) fn for_click(
        item: &Ax,
        action: &str,
        role: &str,
        web: bool,
        watch_open: bool,
    ) -> Self {
        if watch_open && opens_menu(action, role) {
            let deadline = Dispatch::current().limit(Instant::now() + MENU_OPEN_TIMEOUT);
            // Pressing an already open control can close it.
            return if unsafe { menu_beside(**item, deadline) } {
                Self::Immediate
            } else {
                Self::Opening
            };
        }
        if role != "AXMenuItem" || !matches!(action, "AXPress" | "AXPick" | "AXConfirm") {
            return Self::Immediate;
        }
        let parent = |el| unsafe { copy_element_attr(el, "AXParent") };
        let role = |el| unsafe { copy_string_attr(el, "AXRole") };
        let Some(menu) = menu_parent(item, web) else {
            return Self::Immediate;
        };
        if unsafe { copy_children(**item) }
            .iter()
            .any(|child| role(**child).as_deref() == Some("AXMenu"))
        {
            return Self::Immediate;
        }
        if let Some(owner) =
            parent(*menu).filter(|el| role(**el).as_deref() == Some("AXPopUpButton"))
        {
            let title = unsafe { copy_string_attr(**item, "AXTitle") }
                .filter(|title| !title.is_empty())
                .or_else(|| unsafe { copy_string_attr(**item, "AXValue") })
                .unwrap_or_default();
            return Self::Popup {
                owner,
                title,
                before: &[],
                opening: None,
            };
        }
        Self::Command {
            menu: Some(menu),
            before: &[],
        }
    }

    pub(crate) fn waits_for_menu(&self) -> bool {
        !matches!(self, Self::Immediate)
    }

    pub(crate) fn press(self, pid: i32, item: &Ax, action: &str) -> Result<MenuCommit, AXError> {
        let error = unsafe { perform_action(**item, action) };
        if error != kAXErrorSuccess {
            return Err(error);
        }
        let deadline = Dispatch::current().limit(Instant::now() + MENU_COMMIT);
        let windows = |before: &[u32]| new_menu_windows_within(pid, before, Some(deadline));
        let result = match self {
            Self::Immediate => return Ok(MenuCommit::Unconfirmed),
            Self::Opening => wait_for_menu_open(**item).then_some(MenuCommit::Opened),
            Self::Command { menu, before } => wait_for_ax(deadline, || {
                // Some native menus have no separate layer-101 window. A
                // closed menu can still have items. Never enumerate them to
                // see whether it is visible (#9253).
                let visible = || match &menu {
                    None => Some(false),
                    Some(menu) => menu_visible(menu, deadline),
                };
                menu_commit(windows(before), None, visible, || None)
            }),
            Self::Popup {
                owner,
                title,
                before,
                opening,
            } => {
                // Join the opening press before it can reset the button's
                // messaging timeout during a bounded read.
                drop(opening);
                let menus = |end| new_menu_windows_within(pid, before, Some(end));
                let menu_open = |end| popup_menu_is_open_within(*owner, Some(end), None).ok();
                let shown = |end| popup_shown_value_within(*owner, Some(end));
                let committed = |end| {
                    wait_for_ax(end, || {
                        menu_commit(menus(end), Some(&title), || menu_open(end), || shown(end))
                    })
                };
                let soon = || Dispatch::current().limit(Instant::now() + POPUP_CLOSE_TIMEOUT);
                finish_popup_choice(
                    committed(deadline),
                    || {
                        let end = soon();
                        choice_left_open(menus(end), &title, || menu_open(end), || shown(end))
                    },
                    || dismiss_popup_menu(*owner, pid, before),
                    || committed(soon()),
                )
            }
        };
        Ok(result.unwrap_or(MenuCommit::Unconfirmed))
    }
}

/// Use a menu already exposed by the control without pressing its button
/// again. Both routes run the same choice and commit check. Only a failed
/// choice in a menu we opened needs cancellation.
pub(crate) fn choose_popup_item<P>(
    already_open: bool,
    listed: bool,
    open: impl FnOnce() -> (Vec<u32>, P),
    choose: impl FnOnce(&[u32], Option<P>) -> Result<MenuCommit, Refusal>,
    dismiss: impl FnOnce(&[u32]),
) -> Result<MenuCommit, Refusal> {
    let (before, opening) = if listed || already_open {
        (Vec::new(), None)
    } else {
        let (before, press) = open();
        (before, Some(press))
    };
    let opened = opening.is_some();
    let result = choose(&before, opening);
    if opened && result.is_err() {
        dismiss(&before);
    }
    result
}

/// How long a dismissed menu may take to close before Escape is sent.
const POPUP_CLOSE_TIMEOUT: Duration = Duration::from_millis(300);
/// The app tracks its menu inside the AXPress, which would block for the whole default timeout.
const POPUP_PRESS_TIMEOUT_SECONDS: f32 = 0.5;
/// The `AXPress` that opens a popup's menu, on its own thread. Dropping it
/// waits for the press, so no AX call outlives the tool call.
pub(crate) struct OpeningPress(Option<std::thread::JoinHandle<()>>);

impl OpeningPress {
    pub(crate) fn start(popup: Ax) -> Self {
        Self(Some(std::thread::spawn(move || {
            popup.set_timeout(POPUP_PRESS_TIMEOUT_SECONDS);
            let _ = unsafe { perform_action(*popup, "AXPress") };
            popup.set_timeout(0.0);
        })))
    }
}

impl Drop for OpeningPress {
    fn drop(&mut self) {
        if let Some(press) = self.0.take() {
            let _ = press.join();
        }
    }
}

/// How long a menu-opening press waits for its menu to reach the AX tree.
const MENU_OPEN_TIMEOUT: Duration = Duration::from_millis(1000);
/// The longest one AX read of the menu wait may block an unresponsive app.
const MENU_READ_TIMEOUT: Duration = Duration::from_millis(100);

/// A menu can remain in the AX tree when closed. Check its frame before
/// looking inside it, since enumerating a closed NSMenu invokes its delegate.
/// Allow for both the position and size round trips within the budget.
fn menu_visible(menu: &Ax, deadline: Instant) -> Option<bool> {
    let now = Instant::now();
    let budget = (deadline.checked_duration_since(now)? / 2).min(MENU_READ_TIMEOUT);
    menu.read_until(now + budget, |el| {
        Some(unsafe { element_screen_rect(el) }.is_some())
    })
}

/// Whether a menu with items is among `element`'s children or siblings (SwiftUI publishes it in
/// both). Each read is capped, and none starts after `deadline`.
unsafe fn menu_beside(element: AXUIElementRef, deadline: Instant) -> bool {
    use crate::ax::bindings::AXUIElementSetMessagingTimeout;
    let left = || deadline.saturating_duration_since(Instant::now());
    // Caps `node`'s next read at what is left of the budget; false, and no
    // read, once none is.
    let bound = |node: AXUIElementRef| {
        let budget = left();
        !budget.is_zero()
            && unsafe {
                AXUIElementSetMessagingTimeout(node, budget.min(MENU_READ_TIMEOUT).as_secs_f32())
            } == kAXErrorSuccess
            && !left().is_zero()
    };
    let mut nodes = Vec::new();
    if bound(element) {
        nodes = copy_children(element);
        if bound(element) {
            if let Some(parent) =
                copy_element_attr(element, "AXParent").filter(|parent| bound(**parent))
            {
                nodes.extend(copy_children(*parent));
            }
        }
    }
    // The element is the snapshot's; give it the walker's bound back.
    let _ = AXUIElementSetMessagingTimeout(element, crate::ax::tree::AX_MESSAGING_TIMEOUT_SECONDS);
    nodes.iter().any(|node| {
        bound(**node)
            && copy_string_attr(**node, "AXRole").as_deref() == Some("AXMenu")
            && menu_visible(node, deadline) == Some(true)
            && bound(**node)
            && !copy_children(**node).is_empty()
    })
}

/// Do not let the next snapshot overtake a popup or SwiftUI menu opening.
pub(crate) fn wait_for_menu_open(element: AXUIElementRef) -> bool {
    let deadline = Dispatch::current().limit(Instant::now() + MENU_OPEN_TIMEOUT);
    wait_for_ax(deadline, || {
        unsafe { menu_beside(element, deadline) }.then_some(())
    })
    .is_some()
}

/// Longest a pressed menu item may take to open or close its menu.
pub(crate) const MENU_SETTLE: Duration = Duration::from_millis(80);

/// Wait until a hop's menu is on screen and its next item is `ready`: AppKit validates the items
/// before it shows them. `before` holds the menu windows from before the press.
pub(crate) fn settle_opened_menu(pid: i32, before: &[u32], mut ready: impl FnMut() -> bool) {
    wait_for_ax(Instant::now() + MENU_SETTLE, || {
        let opened = new_menu_windows(pid, before).is_some_and(|open| open > 0);
        (opened && ready()).then_some(())
    });
}

/// The popup's `AXMenu` children.
fn popup_menus(popup: AXUIElementRef) -> impl Iterator<Item = Ax> {
    unsafe { copy_children(popup) }
        .into_iter()
        .filter(|child| unsafe { copy_string_attr(**child, "AXRole") }.as_deref() == Some("AXMenu"))
}

/// Whether the popup's menu is open: an `AXMenu` child that lists items.
pub(crate) fn popup_menu_is_open(popup: AXUIElementRef) -> bool {
    popup_menu_is_open_within(popup, None, None).unwrap_or(false)
}

/// Like [`popup_menu_is_open`], clamping every AX IPC to `deadline` and
/// respecting `cancel`, propagating [`crate::ax::responsiveness::AxIpcStop`]
/// instead of swallowing timeouts.
pub(crate) fn popup_menu_is_open_within(
    popup: AXUIElementRef,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
) -> Result<bool, crate::ax::responsiveness::AxIpcStop> {
    use crate::ax::exact_target::read_role_within;
    use crate::ax::responsiveness::{
        apply_messaging_timeout, classify_ipc_error, AxIpcStop, RawTimeoutReset,
        AX_MESSAGING_TIMEOUT_SECONDS,
    };

    let copy_clamped_children = |element: AXUIElementRef| -> Result<Vec<Ax>, AxIpcStop> {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err(AxIpcStop::Timeout);
        }
        let _reset = deadline.map(|_| unsafe { RawTimeoutReset::new(element) });
        let applied =
            unsafe { apply_messaging_timeout(element, deadline, AX_MESSAGING_TIMEOUT_SECONDS) }
                .ok_or(AxIpcStop::Timeout)?;
        let started = Instant::now();
        match unsafe { copy_children_checked(element) } {
            Ok(children) => Ok(children),
            Err(error) => {
                if let Some(stop) =
                    classify_ipc_error(error, started.elapsed(), applied, deadline, Instant::now())
                {
                    Err(stop)
                } else if cancel.is_some_and(|c| c.load(Ordering::Acquire))
                    || deadline.is_some_and(|d| Instant::now() >= d)
                {
                    Err(AxIpcStop::Timeout)
                } else {
                    Ok(Vec::new())
                }
            }
        }
    };

    for child in copy_clamped_children(popup)? {
        if unsafe { read_role_within(*child, deadline, cancel)? }.as_deref() == Some("AXMenu")
            && !copy_clamped_children(*child)?.is_empty()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// What a popup shows: its `AXValue` (the selected item's title), or its
/// `AXTitle` when it reports no value.
pub(crate) fn popup_shown_value(popup: AXUIElementRef) -> String {
    popup_shown_value_within(popup, None).unwrap_or_default()
}

fn popup_shown_value_within(popup: AXUIElementRef, deadline: Option<Instant>) -> Option<String> {
    let ([value, title], stopped) = unsafe {
        crate::ax::batch::copy_string_attrs_within(popup, ["AXValue", "AXTitle"], deadline)
    };
    if stopped.is_some() || deadline.is_some_and(|end| Instant::now() >= end) {
        return None;
    }
    value.filter(|value| !value.is_empty()).or(title)
}

/// Whether a popup showing `shown` shows the item `wanted` (case and
/// surrounding whitespace ignored, as `matching_option` compares).
pub(crate) fn shows_item(shown: &str, wanted: &str) -> bool {
    shown == wanted || shown.trim().to_lowercase() == wanted.trim().to_lowercase()
}

/// Close only a menu we opened, or one left open over a choice its popup already
/// shows. Chromium may ignore AXCancel and need Escape.
pub(crate) fn dismiss_popup_menu(popup: AXUIElementRef, pid: i32, before: &[u32]) {
    for menu in popup_menus(popup) {
        let _ = unsafe { perform_action(*menu, "AXCancel") };
    }
    let closed = || {
        let deadline = Instant::now() + POPUP_CLOSE_TIMEOUT;
        wait_for_ax(deadline, || {
            (new_menu_windows_within(pid, before, Some(deadline)) == Some(0)
                && !popup_menu_is_open_within(popup, Some(deadline), None).ok()?)
            .then_some(())
        })
        .is_some()
    };
    if !closed() {
        // An unreadable window list or a late WindowServer update must
        // never send Escape to a document whose popup has already closed.
        let deadline = Dispatch::current().limit(Instant::now() + POPUP_CLOSE_TIMEOUT);
        if popup_menu_is_open_within(popup, Some(deadline), None) == Ok(true) {
            let _ = crate::input::keyboard::press_key(pid, "escape", &[]);
            closed();
        }
    }
}

/// `Some(true)` once no menu window of `pid` outside `before` is on screen
/// (within 400 ms), `Some(false)` when one still is, `None` when
/// that could not be read.
pub(crate) fn wait_for_new_menus_closed(pid: i32, before: &[u32]) -> Option<bool> {
    wait_until_no_menu(|| new_menu_windows(pid, before), Duration::from_millis(400))
}

fn wait_until_no_menu(
    mut open_menus: impl FnMut() -> Option<usize>,
    timeout: Duration,
) -> Option<bool> {
    let deadline = Instant::now() + timeout;
    wait_for_ax(deadline, || match open_menus() {
        Some(0) => Some(Some(true)),
        Some(_) => None,
        None => Some(None),
    })
    .unwrap_or(Some(false))
}

const MAX_SELECTION_ANCESTORS: usize = 8;

fn is_selectable_container_role(role: &str) -> bool {
    matches!(role, "AXRow" | "AXCell" | "AXListItem" | "AXImage")
}

/// Select the nearest list-like element at or above `element_ptr` and confirm
/// the write through `AXSelected` read-back.
///
/// Finder and other AppKit collection views commonly expose an item's label as
/// an actionable child (`AXTextField`) while the selectable object is its
/// parent `AXRow`. Neither object necessarily advertises `AXPress`, and Finder
/// can return `kAXErrorCannotComplete` for a press on the row. A pointer click
/// selects that row, so the AX equivalent is to set the row's `AXSelected`
/// attribute rather than treating the failed press as terminal.
///
/// Finder icon views expose each selectable file directly as an `AXImage` with
/// an `AXSelected` attribute, so that role is included alongside the standard
/// row-like containers. The fallback remains bounded and requires a successful
/// `AXSelected=true` read-back, so an arbitrary failed image/button press cannot
/// become a claimed success.
pub fn select_nearest_container(element_ptr: usize) -> Option<String> {
    unsafe {
        selectable_containers(element_ptr)
            .find(|(_, container)| {
                set_bool_attr_true(**container, "AXSelected") == kAXErrorSuccess
                    && copy_bool_attr(**container, "AXSelected") == Some(true)
            })
            .map(|(role, _)| role)
    }
}

/// The list-like elements at or above `element_ptr` whose selection can be
/// read, nearest first, with their roles.
unsafe fn selectable_containers(element_ptr: usize) -> impl Iterator<Item = (String, Ax)> {
    ancestry(element_ptr as AXUIElementRef, MAX_SELECTION_ANCESTORS).filter_map(|element| {
        let role = copy_string_attr(*element, "AXRole").unwrap_or_default();
        (is_selectable_container_role(&role) && copy_bool_attr(*element, "AXSelected").is_some())
            .then_some((role, element))
    })
}

/// A retained selection context for proving the settled result of a modified
/// pointer click.
///
/// Reading only the target's `AXSelected` bit is insufficient for multi-select:
/// AppKit can expose a transient target transition while it is still resolving
/// the synthetic gesture, and a modifier-less outcome can replace the prior
/// selection with the target. Keep the target and every selected sibling alive
/// across delivery so callers can require both the intended target transition
/// and preservation of the pre-existing selection.
pub struct SelectionReadback {
    role: String,
    target: Ax,
    peer_model_observed: bool,
    previously_selected_peers: Vec<Ax>,
}

impl SelectionReadback {
    pub fn role(&self) -> &str {
        &self.role
    }

    pub(crate) fn center(&self) -> Option<(f64, f64)> {
        unsafe { element_screen_center(*self.target) }
    }

    pub fn observe(&self) -> Option<(bool, bool)> {
        let target_selected = unsafe { copy_bool_attr(*self.target, "AXSelected") }?;
        let peers_preserved = self.peer_model_observed
            && self
                .previously_selected_peers
                .iter()
                .all(|peer| unsafe { copy_bool_attr(**peer, "AXSelected") } == Some(true));
        Some((target_selected, peers_preserved))
    }
}

/// Capture the nearest selectable container and its currently-selected peers.
/// Returns `None` when the platform does not expose a readable selection model;
/// callers must then leave the action unverifiable instead of inventing proof.
pub fn capture_nearest_container_selection(element_ptr: usize) -> Option<SelectionReadback> {
    unsafe {
        let (role, target) = selectable_containers(element_ptr).next()?;
        let mut peers =
            copy_element_attr(*target, "AXParent").map_or(vec![], |parent| copy_children(*parent));
        let siblings = peers.len();
        peers.retain(|peer| *peer != target);
        let peer_model_observed = peers.len() < siblings;
        peers.retain(|peer| copy_bool_attr(**peer, "AXSelected") == Some(true));
        Some(SelectionReadback {
            role,
            target,
            peer_model_observed,
            previously_selected_peers: peers,
        })
    }
}

fn ensure_ax_enabled_if(
    enabled: Option<bool>,
    action: &str,
    ignores_disabled: impl FnOnce() -> bool,
) -> anyhow::Result<()> {
    if enabled == Some(false) && !ignores_disabled() {
        let detail =
            format!("the target reports AXEnabled=false, so the app would ignore {action}");
        return Err(Refusal::new(RefusalCode::ElementDisabled, detail).into());
    }
    Ok(())
}

fn ensure_ax_enabled(enabled: Option<bool>, action: &str) -> anyhow::Result<()> {
    ensure_ax_enabled_if(enabled, action, || false)
}

const MAX_WEB_ANCESTORS: usize = 40;

fn ignores_disabled_flag_for(
    role: Option<&str>,
    actions: Result<&[String], AXError>,
    in_web_content: bool,
) -> bool {
    !in_web_content
        && role.is_some_and(|role| {
            crate::ax::actions::is_actionless_link(
                role,
                crate::ax::actions::confirmed_empty(actions),
            )
        })
}

/// Whether `start` sits inside web content (`AXWebArea` / document role), so
/// the native actionless `AXLink` `AXEnabled=false` exemption must not apply.
///
/// Walks `AXParent` up to `MAX_WEB_ANCESTORS` steps and returns `false` only
/// once a native `AXWindow`, `AXSheet`, or `AXApplication` boundary is reached
/// with no web-content ancestor. Missing parents or roles, cycles, and depth
/// exhaustion fail closed (`true`) so unreadable ancestry or a deeply nested
/// web DOM never bypasses `element_disabled`.
fn has_web_content_ancestor<E: PartialEq>(
    start: &E,
    mut parent: impl FnMut(&E) -> Option<E>,
    mut role: impl FnMut(&E) -> Option<String>,
) -> bool {
    let mut visited: Vec<E> = Vec::new();
    let mut next = parent(start);
    for _ in 0..MAX_WEB_ANCESTORS {
        let Some(current) = next else {
            return true;
        };
        if start == &current || visited.contains(&current) {
            return true;
        }
        let Some(current_role) = role(&current) else {
            return true;
        };
        if crate::ax::tree::is_web_content_role(&current_role) {
            return true;
        }
        if matches!(
            current_role.as_str(),
            "AXWindow" | "AXSheet" | "AXApplication"
        ) {
            return false;
        }
        next = parent(&current);
        visited.push(current);
    }
    true
}

unsafe fn element_in_web_content(element: AXUIElementRef) -> bool {
    Ax::retain(element).is_none_or(|start| {
        has_web_content_ancestor(
            &start,
            |node| copy_element_attr(**node, "AXParent"),
            |node| copy_string_attr(**node, "AXRole"),
        )
    })
}

/// Inline SwiftUI `AXLink` nodes advertise no AX actions and report
/// `AXEnabled=false` even though clicking them opens the link. Only ignore
/// `AXEnabled=false` when the element is a native (non-web) `AXLink` whose
/// action list is confirmed empty; links advertising any action, links inside
/// `AXWebArea`, and unreadable action or ancestry reads fail closed as
/// disabled.
unsafe fn link_has_confirmed_no_actions(element: AXUIElementRef) -> bool {
    let actions = copy_action_names_checked(element);
    ignores_disabled_flag_for(
        Some("AXLink"),
        actions.as_deref().map_err(|&error| error),
        false,
    )
}

unsafe fn element_ignores_disabled_flag(element: AXUIElementRef) -> bool {
    copy_string_attr(element, "AXRole").as_deref() == Some("AXLink")
        && link_has_confirmed_no_actions(element)
        && !element_in_web_content(element)
}

/// Refuse AX actions that macOS reports as disabled.
///
/// This must be checked immediately before dispatch rather than trusting the
/// cached snapshot value: foreground delivery can make a menu item live after
/// it was resolved, while backgrounding can disable it in the other direction.
pub fn ensure_ax_action_enabled(element_ptr: usize, action: &str) -> anyhow::Result<()> {
    let element = element_ptr as AXUIElementRef;
    let enabled = unsafe { copy_bool_attr(element, "AXEnabled") };
    ensure_ax_enabled_if(enabled, action, || unsafe {
        element_ignores_disabled_flag(element)
    })
}

/// How long a read made right after a foreground activation waits for a
/// control that reports disabled to become enabled.
const ACTIVATION_ENABLE_SETTLE: Duration = Duration::from_millis(750);

/// Like [`ensure_ax_action_enabled`], for a read made right after a foreground
/// activation of `pid`. The window reports focus before the app has handled its
/// activation, so a control that is enabled only while the app is active can
/// still read `AXEnabled=false` for a moment. A notice alone never enables it.
pub fn ensure_ax_action_enabled_after_activation(
    pid: i32,
    element_ptr: usize,
    action: &str,
) -> anyhow::Result<()> {
    let element = element_ptr as AXUIElementRef;
    let mut role_checked = false;
    let mut is_link = false;
    let mut in_web_content: Option<bool> = None;
    let deadline = Instant::now() + ACTIVATION_ENABLE_SETTLE;
    wait_for_ax(deadline, || {
        if unsafe { copy_bool_attr(element, "AXEnabled") } != Some(false) {
            return Some(());
        }
        if !role_checked {
            watch_window(pid, 0);
            role_checked = true;
            is_link = unsafe { copy_string_attr(element, "AXRole") }.as_deref() == Some("AXLink");
        }
        (is_link
            && in_web_content != Some(true)
            && unsafe { link_has_confirmed_no_actions(element) }
            && !*in_web_content.get_or_insert_with(|| unsafe { element_in_web_content(element) }))
        .then_some(())
    })
    .map_or_else(|| ensure_ax_enabled(Some(false), action), Ok)
}

/// The AX action named by a tool's `action` argument. Accepts the short
/// names (`press`, `show_menu`, ...) and the tree's spelling (`showalternateui`,
/// `AXShowAlternateUI`). An unknown name is an error: falling back to AXPress
/// would press a control the caller meant only to reveal.
pub fn map_action(action: &str) -> anyhow::Result<&'static str> {
    let key: String = action
        .chars()
        .filter(|c| *c != '_' && *c != '-')
        .collect::<String>()
        .to_lowercase();
    let key = key.strip_prefix("ax").unwrap_or(&key);
    Ok(match key {
        "press" | "click" => "AXPress",
        "showmenu" | "rightclick" => "AXShowMenu",
        "pick" => "AXPick",
        "confirm" => "AXConfirm",
        "cancel" => "AXCancel",
        "open" => "AXOpen",
        "showalternateui" => "AXShowAlternateUI",
        "showdefaultui" => "AXShowDefaultUI",
        _ => anyhow::bail!(
            "unknown action \"{action}\": use press, show_menu, pick, confirm, cancel, open, \
             show_alternate_ui or show_default_ui"
        ),
    })
}

/// Ask an element to take the keyboard focus. Success says nothing about where the focus is: read
/// it back before any key.
pub fn focus_element(element_ptr: usize) -> anyhow::Result<()> {
    crate::events::invalidate_focused_ui_element_epoch();
    let err = unsafe { set_bool_attr_true(element_ptr as AXUIElementRef, "AXFocused") };
    crate::events::invalidate_focused_ui_element_epoch();
    if err == kAXErrorSuccess {
        Ok(())
    } else {
        // Focus errors are often benign (element doesn't support focus).
        tracing::warn!("AXSetAttribute(AXFocused) returned {err}");
        Ok(())
    }
}

/// Report whether `element_ptr` is the application's currently focused element.
///
/// This is a read-only confirmation for the foreground typing rung: an
/// `AXFocused` write can be accepted by the element and then immediately
/// clobbered when AppKit installs the window's remembered first responder, so
/// "the write returned success" is not evidence that focus stuck.
///
/// A `false` return is deliberately conservative: an app whose
/// `AXFocusedUIElement` is unreadable reports not-focused, which at worst costs
/// one extra re-apply.
pub fn is_element_focused(pid: i32, element_ptr: usize) -> bool {
    let focused = focused_element_of_pid(pid);
    focused.is_some() && focused == unsafe { Ax::retain(element_ptr as AXUIElementRef) }
}

/// Report whether `element_ptr` holds keyboard focus, by either readback.
///
/// The application's `AXFocusedUIElement` is the stronger signal, but for
/// web content (the Tauri fixture) in a background window it does not name
/// the DOM control even after the control took focus, so a targeted
/// background `press_key` was refused although the key would have landed.
/// Accept the control's own `AXFocused = true` too, unless the app's focus is
/// outside the control's page: a page keeps its focused field while the
/// browser's address bar has the keyboard. A write that AppKit clobbered reads
/// back `false` either way.
pub fn element_has_keyboard_focus(pid: i32, element_ptr: usize) -> bool {
    is_element_focused(pid, element_ptr)
        || (unsafe { copy_bool_attr(element_ptr as AXUIElementRef, "AXFocused") } == Some(true)
            && !crate::os::clicked_field::app_focus_is_off_page(pid, element_ptr))
}

fn focus_unconfirmed() -> Refusal {
    let detail = "the element did not take the keyboard focus, so click it first";
    Refusal::new(RefusalCode::OperationFailed, detail).reason("target_focus_unconfirmed")
}

/// Focus `target` and confirm it holds keyboard focus before `dispatch` runs.
/// Nothing is dispatched to a target whose focus is not confirmed within
/// 200 ms; `None` dispatches as is.
pub fn with_confirmed_key_focus<T>(
    pid: i32,
    target: Option<usize>,
    mut focus: impl FnMut(usize) -> anyhow::Result<()>,
    mut is_focused: impl FnMut(usize) -> bool,
    dispatch: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    if let Some(target) = target {
        watch_window(pid, 0);
        wait_for_ax(
            Instant::now() + Duration::from_millis(200),
            || match focus(target) {
                Ok(()) => is_focused(target).then_some(Ok(())),
                Err(error) => Some(Err(error)),
            },
        )
        .unwrap_or_else(|| Err(focus_unconfirmed().into()))?;
    }
    dispatch()
}

#[cfg(test)]
mod wait_tests;

#[cfg(test)]
mod tests {
    #[test]
    fn action_names_accept_the_tree_spelling_and_refuse_unknown_ones() {
        use super::map_action;
        assert_eq!(map_action("press").unwrap(), "AXPress");
        assert_eq!(
            map_action("show_alternate_ui").unwrap(),
            "AXShowAlternateUI"
        );
        assert_eq!(map_action("showalternateui").unwrap(), "AXShowAlternateUI");
        assert_eq!(map_action("AXShowDefaultUI").unwrap(), "AXShowDefaultUI");
        assert_eq!(map_action("right_click").unwrap(), "AXShowMenu");
        // An unknown name must not fall back to pressing the control.
        assert!(map_action("hover").is_err());
    }

    use super::*;

    #[test]
    fn disabled_elements_are_refused_before_dispatch() {
        let error = ensure_ax_enabled(Some(false), "AXPick").unwrap_err();
        let refusal = Refusal::from(error);
        assert!(refusal.is(RefusalCode::ElementDisabled));
        assert!(refusal.to_string().contains("AXPick"));
        // A foreground retry does not enable a disabled control.
        assert_eq!(refusal.fault().unwrap().escalation, None);
    }

    #[test]
    fn enabled_or_unreported_state_is_allowed() {
        assert!(ensure_ax_enabled_if(Some(true), "AXPress", || {
            panic!("must not probe when AXEnabled=true")
        })
        .is_ok());
        assert!(ensure_ax_enabled_if(None, "AXPress", || {
            panic!("must not probe when AXEnabled is absent")
        })
        .is_ok());
    }

    #[test]
    fn only_confirmed_actionless_axlinks_ignore_axenabled_false() {
        let empty: Vec<String> = vec![];
        let nameless = vec!["Name:\nTarget:0x0".to_owned(), " ".to_owned()];
        let press = vec!["AXPress".to_owned()];
        let menu = vec!["AXShowMenu".to_owned()];
        let custom = vec!["Name:Open\nTarget:0x0\nSelector:(null)".to_owned()];

        assert!(ignores_disabled_flag_for(Some("AXLink"), Ok(&empty), false));
        assert!(ignores_disabled_flag_for(
            Some("AXLink"),
            Ok(&nameless),
            false
        ));
        assert!(ignores_disabled_flag_for(
            Some("AXLink"),
            Err(kAXErrorNoValue),
            false
        ));
        assert!(ignores_disabled_flag_for(
            Some("AXLink"),
            Err(kAXErrorAttributeUnsupported),
            false
        ));
        assert!(ignores_disabled_flag_for(
            Some("AXLink"),
            Err(kAXErrorActionUnsupported),
            false
        ));
        assert!(ignores_disabled_flag_for(
            Some("AXLink"),
            Err(kAXErrorNotImplemented),
            false
        ));
        assert!(ensure_ax_enabled_if(Some(false), "AXPress", || true).is_ok());

        // Inside web content (AXWebArea), even confirmed-actionless links stay disabled.
        assert!(!ignores_disabled_flag_for(Some("AXLink"), Ok(&empty), true));
        assert!(!ignores_disabled_flag_for(
            Some("AXLink"),
            Err(kAXErrorNoValue),
            true
        ));

        // Links advertising any action still fail as disabled.
        assert!(!ignores_disabled_flag_for(
            Some("AXLink"),
            Ok(&press),
            false
        ));
        assert!(!ignores_disabled_flag_for(Some("AXLink"), Ok(&menu), false));
        assert!(!ignores_disabled_flag_for(
            Some("AXLink"),
            Ok(&custom),
            false
        ));

        // Unreadable action reads fail closed so a disabled link is never bypassed.
        for error in [
            kAXErrorCannotComplete,
            kAXErrorInvalidUIElement,
            kAXErrorFailure,
            kAXErrorAPIDisabled,
        ] {
            assert!(
                !ignores_disabled_flag_for(Some("AXLink"), Err(error), false),
                "{error}"
            );
        }

        // Other roles and missing roles never ignore AXEnabled=false.
        assert!(!ignores_disabled_flag_for(
            Some("AXButton"),
            Ok(&empty),
            false
        ));
        assert!(!ignores_disabled_flag_for(
            Some("AXStaticText"),
            Ok(&empty),
            false
        ));
        assert!(!ignores_disabled_flag_for(None, Ok(&empty), false));
    }

    #[test]
    fn web_content_ancestor_walk_detects_web_areas_and_fails_closed() {
        #[derive(Clone, Copy)]
        struct Node {
            parent: Option<usize>,
            role: Option<&'static str>,
        }
        // Native sheet chain: 2(AXLink) -> 1(AXStaticText) -> 0(AXSheet)
        // Native window chain: 4(AXLink) -> 3(AXWindow)
        // Web chain: 7(AXLink) -> 6(AXGroup) -> 5(AXWebArea) -> 3(AXWindow)
        // DocumentWeb chain: 9(AXLink) -> 8(AXDocumentWeb) -> 3(AXWindow)
        // Missing parent: 11(AXLink) -> 10(AXGroup, parent None)
        // Missing role: 13(AXLink) -> 12(None role) -> 3(AXWindow)
        // Cycle: 15(AXLink) -> 14(AXGroup -> 15)
        let tree = [
            Node {
                parent: None,
                role: Some("AXSheet"),
            },
            Node {
                parent: Some(0),
                role: Some("AXStaticText"),
            },
            Node {
                parent: Some(1),
                role: Some("AXLink"),
            },
            Node {
                parent: None,
                role: Some("AXWindow"),
            },
            Node {
                parent: Some(3),
                role: Some("AXLink"),
            },
            Node {
                parent: Some(3),
                role: Some("AXWebArea"),
            },
            Node {
                parent: Some(5),
                role: Some("AXGroup"),
            },
            Node {
                parent: Some(6),
                role: Some("AXLink"),
            },
            Node {
                parent: Some(3),
                role: Some("AXDocumentWeb"),
            },
            Node {
                parent: Some(8),
                role: Some("AXLink"),
            },
            Node {
                parent: None,
                role: Some("AXGroup"),
            },
            Node {
                parent: Some(10),
                role: Some("AXLink"),
            },
            Node {
                parent: Some(3),
                role: None,
            },
            Node {
                parent: Some(12),
                role: Some("AXLink"),
            },
            Node {
                parent: Some(15),
                role: Some("AXGroup"),
            },
            Node {
                parent: Some(14),
                role: Some("AXLink"),
            },
        ];
        let in_web = |start: usize| {
            has_web_content_ancestor(
                &start,
                |&id| tree[id].parent,
                |&id| tree[id].role.map(str::to_owned),
            )
        };
        assert!(!in_web(2));
        assert!(!in_web(4));
        assert!(in_web(7));
        assert!(in_web(9));
        assert!(in_web(11));
        assert!(in_web(13));
        assert!(in_web(15));
        // Exceeding MAX_WEB_ANCESTORS without a window/sheet boundary fails closed.
        assert!(has_web_content_ancestor(
            &0usize,
            |&id| Some(id + 1),
            |_| Some("AXGroup".to_owned()),
        ));
    }

    #[test]
    fn selection_fallback_is_limited_to_collection_item_roles() {
        for role in ["AXRow", "AXCell", "AXListItem", "AXImage"] {
            assert!(is_selectable_container_role(role), "{role}");
        }
        for role in ["AXButton", "AXTextField", "AXWindow", "AXOutline"] {
            assert!(!is_selectable_container_role(role), "{role}");
        }
    }
}
