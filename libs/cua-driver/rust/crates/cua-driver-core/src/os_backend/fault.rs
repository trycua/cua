// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Why input did not go out, or did not all go out. A closed set: native code
//! names the reason and the evidence, and `wire` writes the code, the
//! sentence and the way on.

use super::Refusal;
use crate::{
    action_record::{ActionExecutionRecord, ActionTransport},
    background_input::BackgroundRefusal,
    capture_runtime::{admission_error_code, admission_session_hint},
    unfocused_text::UntargetedTextRefusal,
    user_activity::Policy,
};
use cua_driver_contract::ActionEffect;
use std::time::Duration;

/// A refused input with what is known around it.
#[derive(Debug)]
pub struct Blocked {
    pub fault: InputFault,
    /// The point a pixel action resolved to, so that a mistaken coordinate
    /// frame is visible.
    pub at: Option<PixelPoint>,
    pub caution: Option<Caution>,
    /// What the recording keeps of input that went out all the same.
    pub sent: Option<Box<ActionExecutionRecord>>,
}

/// One pixel in both frames: as the caller passed it, and on the screen.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PixelPoint {
    pub window: (i32, i32),
    pub screen: Option<(i32, i32)>,
}

/// Something the caller must know beside the answer, whichever it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Caution {
    /// The desktop could not be put back as it was.
    Cleanup(String),
    /// The app is still inside the accessibility action sent to it, most
    /// likely with a dialog open, and takes no key until it returns.
    ActionStillRunning { pid: u32 },
    /// The operator allows a brief foreground step, and one was made.
    BriefForeground {
        frontmost_restored: bool,
        /// `None` when the pointer could not be read.
        pointer_restored: Option<bool>,
    },
}

/// An argument that names nothing this OS can act on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BadArgument {
    CaptureWithDesktopFrame,
    CaptureWithDebugImage,
    DebugImageNeedsWindow,
    WindowIdOutOfRange,
    NoWindow {
        pid: u32,
    },
    WindowIdRequired {
        tool: &'static str,
    },
    ElementRequired {
        tool: &'static str,
    },
    ElementOrPointRequired {
        tool: &'static str,
    },
    /// The element has no such action.
    ElementAction {
        index: usize,
        action: String,
        why: String,
    },
    KeyChord(String),
}

/// How a target reported that it is disabled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disabled {
    Element,
    /// The element or the window that owns it, which a modal dialog disables.
    ElementOrWindow,
    /// Some controls are disabled only while their app is in the background.
    WhileInBackground,
}

/// Why a token's element can't be acted on now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unreachable {
    /// It is gone from the live tree.
    Gone {
        index: Option<usize>,
        detail: String,
    },
    /// A sheet covers it, or nothing says whether one does.
    BehindSheet,
    /// It is no longer the control that was observed.
    Changed,
    /// Another control is at the pixel now than when the call began.
    PointChanged {
        at: (i32, i32),
    },
    /// Nothing proves that it is in the window the call names.
    ScopeUnproven {
        window: u64,
        reason: String,
    },
    /// It is scrolled out of view, or something of its own window covers it.
    OutOfView {
        index: usize,
        at: (i32, i32),
        verb: &'static str,
    },
    /// It was read while its window was minimized.
    ReadWhileMinimized {
        index: usize,
        at: (i32, i32),
    },
    WindowMinimized {
        index: usize,
        verb: &'static str,
    },
    /// Another control owns the point the element's frame names.
    PointOwned {
        index: usize,
        at: (i32, i32),
        owner: String,
    },
    /// It says where it is nowhere.
    NoBounds {
        index: usize,
        reason: String,
        action_error: Option<String>,
    },
}

/// What did not answer in time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Silent {
    Window {
        window: u64,
        within: Duration,
    },
    /// Whether the element is enabled.
    Enabled,
    /// Whether the element scrolled into view.
    ScrollIntoView {
        index: usize,
    },
    /// An accessibility read. Nothing was sent.
    Read {
        detail: String,
    },
    /// An accessibility action that was already sent.
    Action {
        detail: String,
    },
}

/// The window over a point.
#[derive(Clone, Debug, PartialEq)]
pub struct Cover {
    pub window: u64,
    pub pid: Option<u32>,
    pub app: Option<String>,
    pub title: Option<String>,
    pub layer: Option<i32>,
    /// `x, y, width, height`.
    pub bounds: Option<[f64; 4]>,
    /// The window whose tree holds the cover's elements.
    pub host: Option<u64>,
}

/// Why background input can't reach the target. Each has its own way on.
#[derive(Clone, Debug, PartialEq)]
pub enum NoBackground {
    /// No route here carries live modifier keys but the real input queue.
    Modifiers {
        event: Event,
    },
    /// The surface drops this event.
    Dropped {
        class: String,
        event: Event,
    },
    /// The coordinate actuator failed. `begun` input may have landed.
    Injection {
        class: String,
        event: Event,
        cause: String,
        why: Injection,
        begun: bool,
    },
    /// Chromium drops accessibility writes to a window nobody can see.
    ChromiumOccluded {
        class: String,
    },
    /// A XAML window offers no element for the chord.
    XamlChord {
        class: String,
        keys: String,
        cause: String,
    },
    /// The window could not be kept from activating.
    ActivationGuard {
        cause: String,
    },
    /// UI Automation did not say whether it clicked.
    ClickUnanswered {
        status: String,
    },
    DialogButton {
        reason: String,
    },
    /// A pattern call failed first and may still have clicked.
    EarlierCallFailed {
        index: usize,
        calls: Vec<ActionTransport>,
        /// The code of the refusal that ended the action.
        cause: Option<String>,
        /// The fallback input itself failed.
        sending: bool,
    },
    UnfocusedText {
        window: u64,
        class: String,
        why: UntargetedTextRefusal,
    },
    /// This session has no actuator that works without the focus.
    NoActuator {
        detail: String,
        /// Why the foreground does not work here either.
        no_foreground: Option<String>,
        /// What the host can set up to get one.
        setup: Vec<Setup>,
    },
    /// The compositor's agent seat does not take this request.
    Seat {
        detail: String,
    },
    /// The toolkit reads the hardware pointer or drops routed events.
    Toolkit {
        pid: u32,
        name: &'static str,
        why: &'static str,
        event: Event,
    },
    /// The daemon has no valid connection to the window server.
    WindowServerConnection {
        pid: u32,
        window: Option<u64>,
        status: i32,
    },
    /// Opening a menu raises its window over the user's.
    MenuWouldRaise {
        pid: u32,
        window: u64,
        target: String,
        menu: RaisingMenu,
        doing: String,
        current: Option<String>,
    },
    /// The menu item stays disabled while its app is behind.
    MenuItem {
        reason: String,
    },
    /// A web drop-down raises the browser as it opens.
    WebSelect {
        pid: u32,
        window: u64,
        target: String,
        current: String,
    },
    ElectronDrag {
        reason: String,
    },
    /// The drag became a drag-and-drop session, which follows the real pointer.
    DragSession {
        pid: u32,
        window: u64,
    },
    ElectronScroll,
    PointFocus {
        detail: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Injection {
    Failed,
    Occluded,
    /// The target runs at a higher integrity level.
    Uipi,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Setup {
    Uinput,
    AccessibilityBus,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RaisingMenu {
    /// A pop-up button whose item was to be chosen. `type_select` says why
    /// typing its title into the closed button did not choose it.
    Choose {
        type_select: Option<&'static str>,
    },
    /// A pop-up button that was to be opened.
    Open,
    Context,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Click,
    Drag,
    Scroll,
    Move,
    Key,
    KeyCombo,
    Text,
}

/// Why the foreground could not be used, or did not hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoForeground {
    /// Nothing was sent.
    Refused,
    TimedOut,
    /// Input went out, and another window is in front now.
    Changed,
    /// The target was not seen to read the input.
    Stalled,
    TextStalled,
}

/// An app that forwards physical keys to a guest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyForwarder {
    ScreenSharing,
    IosSimulator,
}

/// What a compositor's agent seat said of input it did not finish.
#[derive(Clone, Debug, PartialEq)]
pub struct SeatReply {
    pub foreground: bool,
    pub reason: String,
    pub detail: String,
    /// Keys or wheel packets acknowledged before it stopped.
    pub acknowledged: Option<u32>,
    /// The connection ended with input under way.
    pub unknown: bool,
}

/// What a prior accessibility write left when the keys were refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AxWrite {
    NotTried,
    Rejected,
    Unchanged,
    Unverifiable,
}

#[derive(Debug, thiserror::Error)]
#[error("{}", crate::wire::input_fault(self).text)]
pub enum InputFault {
    /// Native code failed, and its message is the whole answer.
    Native(String),
    Argument(BadArgument),
    /// The screenshot behind the point can't admit the click.
    Capture {
        code: String,
        detail: String,
        hint: Option<String>,
    },
    Element {
        tool: &'static str,
        why: Unreachable,
    },
    Disabled {
        tool: &'static str,
        pid: u32,
        window: Option<u64>,
        why: Disabled,
    },
    Silent {
        tool: &'static str,
        why: Silent,
    },
    /// Another window is over the point.
    Occluded {
        event: Event,
        window: u64,
        pid: Option<u32>,
        screen: (f64, f64),
        /// The target's own popup is.
        same_app: bool,
        by: Cover,
    },
    PointOutside {
        window: u64,
        screen: (i32, i32),
        at: (i32, i32),
        bounds: [i32; 4],
    },
    /// The window is gone, or another process's.
    WindowOwner {
        pid: u32,
        window: u64,
        owner: Option<(u32, Option<String>)>,
    },
    /// The exact-target decision, with its own code.
    Gate {
        pid: u32,
        window: u64,
        refusal: BackgroundRefusal,
        /// The app's key window, when it is another one that takes the action.
        key_window: Option<u64>,
    },
    Background(NoBackground),
    Foreground {
        why: NoForeground,
        detail: String,
        window: Option<u64>,
        restored: bool,
    },
    /// This desktop has no foreground route for the request, and names
    /// another way.
    NoForegroundRoute {
        detail: String,
        way: String,
    },
    Seat(SeatReply),
    /// Input that went out and may or may not have landed.
    Lost {
        cause: String,
        record: Box<ActionExecutionRecord>,
    },
    /// The window server did not answer. Nothing was sent.
    WindowServerBusy {
        pid: u32,
        window: u64,
        reason: String,
    },
    /// No key was sent, because the target did not show that it has the focus.
    FocusUnconfirmed {
        detail: String,
    },
    /// A popup's grab holds the keyboard.
    KeyboardGrabbed {
        popup: u64,
        detail: String,
        owner: Option<u32>,
    },
    /// The app is inside an accessibility action and would freeze on a key.
    ActionRunning {
        pid: u32,
        focus_unread: bool,
    },
    /// The chord is the window manager's.
    WmChord {
        keys: String,
        pid: u32,
    },
    CloseWindow {
        keys: String,
        pid: u32,
        window: u64,
        detail: String,
    },
    ForwardsKeys {
        tool: &'static str,
        app: KeyForwarder,
    },
    /// The browser's own field has the focus, not the page's.
    PasteIntoBrowserField,
    ConsoleHost {
        class: String,
    },
    /// The pointer route failed before a press.
    Pointer {
        detail: String,
    },
    ModifiedDrag {
        detail: String,
    },
    /// The whole text would outlast the transport.
    TextBudget {
        chars: usize,
        estimated_ms: u64,
        budget_ms: u64,
        per_char_ms: u64,
        max_chunk: usize,
        ax: AxWrite,
    },
    /// Part of the text went out.
    TextPartial {
        chars: usize,
        delivered: usize,
    },
    /// Characters the keyboard layout has no key for were skipped.
    TextSkipped {
        chars: usize,
        skipped: String,
        effect: ActionEffect,
    },
    OptionNotFound {
        index: usize,
        value: String,
        options: Vec<String>,
        detail: Option<String>,
    },
    NotApplied {
        index: usize,
        seen: Option<String>,
        route: WriteRoute,
    },
    /// The element takes no value, and there is no keyboard to fall back on.
    NoWriteRoute {
        index: usize,
        detail: String,
    },
    /// The element shows a file's name, which is not written by its value.
    FileName {
        pid: u32,
        window: u64,
        why: FileName,
    },
    /// An app's scripting interface needs the user's consent, or a save's
    /// outcome is unknown.
    Script {
        code: &'static str,
        reason: String,
        saved: Option<bool>,
    },
    /// It went out and failed on the way: the target must be read again.
    Interrupted {
        tool: &'static str,
        detail: String,
        cell: Option<String>,
    },
    /// The user kept using the mouse or keyboard.
    UserBusy {
        doing: String,
        waited: Duration,
        policy: Policy,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteRoute {
    Win32Edit,
    Accessibility,
    /// LibreOffice takes keys, and no accessibility writes.
    LibreOffice,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileName {
    /// A list row whose file the driver can't name.
    ListRow,
    GetInfo,
    /// Finder did not do the rename.
    Rename {
        old: String,
        cause: &'static str,
        reason: String,
        indeterminate: bool,
    },
}

impl From<InputFault> for Blocked {
    fn from(fault: InputFault) -> Self {
        Self {
            fault,
            at: None,
            caution: None,
            sent: None,
        }
    }
}

impl From<InputFault> for Refusal {
    fn from(fault: InputFault) -> Self {
        Self::Input(Box::new(fault.into()))
    }
}

/// A screenshot that can't admit the click it was taken for.
impl InputFault {
    pub fn capture(error: &anyhow::Error) -> Self {
        Self::Capture {
            code: admission_error_code(error).to_owned(),
            detail: error.to_string(),
            hint: admission_session_hint(error).map(|hint| hint.to_string()),
        }
    }
}

impl From<NoBackground> for Refusal {
    fn from(why: NoBackground) -> Self {
        InputFault::Background(why).into()
    }
}

impl From<BadArgument> for Refusal {
    fn from(bad: BadArgument) -> Self {
        InputFault::Argument(bad).into()
    }
}

/// Why a call ended before native code acted for it.
#[derive(Clone, Debug, PartialEq)]
pub enum Withheld {
    /// The session's screen is locked, in the words of the probe.
    ScreenLocked(String),
    /// Whether it is locked could not be read.
    LockUnknown(String),
    /// Desktop coordinates without a desktop screenshot in this session.
    DesktopUnread {
        tool: &'static str,
        session_missing: bool,
    },
    /// The display is off and would not wake, so there is nothing to capture.
    DisplayAsleep(String),
    /// The target is a consent or security prompt of this process.
    SecurityPrompt { owner: String },
    /// A desktop action would take the user's pointer to a window behind.
    UserPointer {
        event: Event,
        at: (f64, f64),
        pid: u32,
        window: u64,
        app: String,
        /// The browser tools reach it without the pointer.
        browser: bool,
    },
    /// Real pointer input was asked for in the background.
    DesktopInBackground(&'static str),
    /// `owner` is `None` when the window is gone.
    WindowTarget {
        pid: u64,
        window: u64,
        owner: Option<u32>,
    },
    /// No live cursor overlay can serve the call.
    Overlay {
        facility: &'static str,
        reason: &'static str,
        message: String,
    },
    /// The menu path names nothing that can be chosen.
    MenuPath(String),
    /// A capture could not be kept for later actions.
    Capture(String),
}

impl From<Withheld> for Refusal {
    fn from(why: Withheld) -> Self {
        Self::Withheld(why)
    }
}
