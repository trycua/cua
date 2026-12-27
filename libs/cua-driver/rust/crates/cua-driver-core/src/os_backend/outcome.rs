// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What became of input that went out. Native code names the route, the
//! evidence and what it noticed; core knows what was asked, and `wire` writes
//! both down.

use super::{Click, Drag, Hover, InputFault, Key, Refusal, Scroll, Text};
use crate::{
    action_record::{
        ActionEffect, ActionEscalation, ActionEvidence, ActionExecutionRecord, ActionTransport,
        ActualDelivery, EscalationKind, EvidenceKind, RequestedDelivery,
    },
    os_backend::{Caution, Input, OsBackend, SameAppWindow},
};
use std::time::Duration;

/// Input native code sent. Input it did not send is a [`Refusal`].
#[derive(Clone, Debug)]
pub struct DeliveryOutcome {
    /// The native route, the mode it used, and what the target showed of the
    /// effect. Core fills in the mode the caller requested.
    pub record: ActionExecutionRecord,
    /// The accessibility action that stood in for the input.
    pub action: Option<String>,
    /// What the OS calls the element that took it.
    pub element: Option<ElementName>,
    /// The pixel the input was sent to, on the screen.
    pub screen: Option<(f64, f64)>,
    pub notes: Vec<Note>,
    /// A PNG published after the text.
    pub image: Option<Vec<u8>>,
}

/// An element as the OS names it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ElementName {
    pub role: String,
    pub label: String,
}

/// What was asked, in the terms of the call.
#[derive(Clone, Debug, PartialEq)]
pub enum Did {
    Click {
        button: String,
        count: usize,
        modifiers: Vec<String>,
    },
    Hover,
    Drag {
        to: (f64, f64),
        button: String,
        modifiers: Vec<String>,
    },
    Scroll {
        direction: &'static str,
        by: &'static str,
        amount: usize,
    },
    Key(String),
    Text {
        chars: usize,
    },
    Value(String),
    Menu(Vec<String>),
}

/// Where a call aimed it. All empty is whatever has the pointer or the keys.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Place {
    pub pid: Option<u32>,
    pub window: Option<u64>,
    pub element: Option<usize>,
    pub point: Option<(f64, f64)>,
}

/// An action in the words of [`Did`].
pub(crate) trait Describe {
    fn did(&self) -> Did;
}

impl Describe for Click {
    fn did(&self) -> Did {
        Did::Click {
            button: self.button.clone(),
            count: self.count,
            modifiers: self.modifiers.clone(),
        }
    }
}

impl Describe for Hover {
    fn did(&self) -> Did {
        Did::Hover
    }
}

impl Describe for Drag {
    fn did(&self) -> Did {
        Did::Drag {
            to: self.to,
            button: self.button.clone(),
            modifiers: self.modifiers.clone(),
        }
    }
}

impl Describe for Scroll {
    fn did(&self) -> Did {
        Did::Scroll {
            direction: self.direction.as_str(),
            by: self.by.as_str(),
            amount: self.amount,
        }
    }
}

impl Describe for Key {
    fn did(&self) -> Did {
        let mut chord = self.modifiers.clone();
        chord.push(self.key.clone());
        Did::Key(chord.join("+"))
    }
}

impl Describe for Text {
    fn did(&self) -> Did {
        Did::Text {
            chars: self.text.chars().count(),
        }
    }
}

impl Describe for String {
    fn did(&self) -> Did {
        Did::Value(self.clone())
    }
}

impl<B: OsBackend, T> Input<B, T> {
    pub(crate) fn place(&self) -> Place {
        Place {
            pid: (!self.desktop && self.pid != 0).then_some(self.pid),
            window: self.window_id,
            element: self.index(),
            point: self.point,
        }
    }
}

impl DeliveryOutcome {
    /// Sent by `transport`; nothing yet says whether it had an effect.
    pub fn sent(transport: ActionTransport, mode: impl Into<ActualDelivery>) -> Self {
        let mut record = ActionExecutionRecord::new(
            ActionEffect::Unverifiable,
            transport,
            RequestedDelivery::Background,
        );
        record.actual_delivery = Some(mode.into());
        Self {
            record,
            action: None,
            element: None,
            screen: None,
            notes: Vec::new(),
            image: None,
        }
    }

    /// Sent to whatever has the pointer or the keyboard, not to one window.
    pub fn untargeted(transport: ActionTransport) -> Self {
        Self::sent(transport, ActualDelivery::NotApplicable)
    }

    /// The target shows the effect.
    pub fn verified(self, kind: EvidenceKind, detail: impl Into<String>) -> Self {
        self.effect(ActionEffect::Confirmed).evidence(kind, detail)
    }

    pub fn effect(mut self, effect: ActionEffect) -> Self {
        self.record.effect = effect;
        self
    }

    /// Add what was observed. The first observation of a kind is the one kept.
    pub fn evidence(mut self, kind: EvidenceKind, detail: impl Into<String>) -> Self {
        let evidence = &mut self.record.evidence;
        if evidence.iter().all(|known| known.kind != kind) {
            let detail = detail.into();
            evidence.push(ActionEvidence { kind, detail });
        }
        self
    }

    /// How many of the action's parts the target acknowledged.
    pub fn counted(mut self, delivered: u32) -> Self {
        self.record.delivered_count = Some(delivered);
        self
    }

    /// What the recording keeps beside the summary.
    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        self.record.detail = Some(detail.into());
        self
    }

    /// The accessibility action that was performed instead of pointer input.
    pub fn by(mut self, action: impl Into<String>) -> Self {
        self.action = Some(action.into());
        self
    }

    pub fn on(mut self, role: impl Into<String>, label: impl Into<String>) -> Self {
        self.element = Some(ElementName {
            role: role.into(),
            label: label.into(),
        });
        self
    }

    pub fn at(mut self, x: f64, y: f64) -> Self {
        self.screen = Some((x, y));
        self
    }

    pub fn note(mut self, note: Note) -> Self {
        self.notes.push(note);
        self
    }

    /// [`Self::note`], if there is one.
    pub fn noted(mut self, note: Option<Note>) -> Self {
        self.notes.extend(note);
        self
    }

    pub fn image(mut self, png: Vec<u8>) -> Self {
        self.image = Some(png);
        self
    }

    /// Another way to try when this one had no effect.
    pub fn escalate(mut self, kind: EscalationKind, reason: impl Into<String>) -> Self {
        self.record.escalation = Some(ActionEscalation {
            kind,
            detail: Some(reason.into()),
        });
        self
    }

    /// Input that went out and may or may not have taken effect: an error that
    /// says so, so that nobody sends it a second time.
    pub fn lost(self, cause: impl Into<String>) -> Refusal {
        InputFault::Lost {
            cause: cause.into(),
            record: Box::new(self.record),
        }
        .into()
    }
}

/// Something the caller should know beside what was done. A closed set: `wire`
/// has the sentence for each.
#[derive(Clone, Debug, PartialEq)]
pub enum Note {
    Caution(Caution),
    /// What the window list showed after the action.
    Changes(Changes),
    /// Clicking opened a same-app window: this is where to act next.
    OpenedWindow(SameAppWindow),
    /// The window that held the focus closed.
    ClosedWindow,
    /// A menu or list is open in the accessibility tree now, with these items.
    MenuOpen {
        items: Vec<String>,
    },
    /// The target keeps the focus: giving it back would close the menu the
    /// action opened.
    MenuKeepsFocus,
    /// The menu that was asked for did not show within the wait.
    MenuNotSeen {
        waited: Duration,
    },
    /// The app had not returned from the action when the wait ended.
    StillRunning,
    /// The input went to the key window as it was before the lock.
    ScreenLocked,
    /// Chromium drops background keys unless its page has the focus.
    ChromiumKeys,
    /// The field belongs to the browser itself, not to the page.
    BrowserField,
    /// Text that shows but that the page may not have been told about.
    WebEcho,
    /// The shown text of a list box changed, which is not yet a choice.
    ShownOnly,
    /// The caret could not be read, so the text went in at the end.
    CaretUnknown,
    /// Text that a terminal echoes shows only what it was sent.
    Terminal,
    /// A key that submits was sent after the text.
    Submitted,
    /// The text went in, but the key that submits it was not sent.
    ReturnWithheld {
        why: &'static str,
    },
    /// The page took the text and has not shown it yet.
    ShowsLater,
    /// The control shows the value, which does not prove that the app took it.
    NotCommitted {
        why: String,
    },
    /// The app came over the user's window, or activated itself, during the
    /// call, and the driver undid it.
    PutBack {
        raised: bool,
        activated: bool,
    },
    /// Text was typed again after its end did not show.
    Retyped {
        chars: usize,
    },
    /// What the field reads as now.
    ReadsBack(String),
    /// Only the drawn cursor moved.
    CursorOnly,
    /// The same, where only a desktop hover moves the real pointer.
    HoverNeedsDesktop,
    /// This page is for the browser tools.
    UseBrowserTools {
        pid: u32,
        window: Option<u64>,
    },
    /// A hover showed this.
    Appeared(String),
    /// A hover over an app that is not the active one, which shows no tooltip.
    NoTooltip {
        app: String,
    },
    /// The app saw a hover and showed no tooltip, which it may keep for the
    /// user's own pointer.
    TooltipNeedsDesktop,
    /// Nothing changed that the OS could tell.
    NothingChanged,
    /// The nearest element that can do it took the action.
    Ancestor {
        role: String,
    },
    /// Where a scroll stopped: the end of the content.
    ScrollEnd,
    /// The native scroll position before and after.
    Scrolled {
        from: f64,
        to: f64,
    },
    /// The foreground did not stay with the target.
    FocusElsewhere {
        now: String,
    },
    /// The value was entered with keys, because a direct write did not stay.
    EnteredByKeys,
    /// A document's edited state after the write.
    Document {
        edited: bool,
    },
}

/// How the window list changed around one action.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Changes {
    /// Windows the action opened, as app and title.
    pub opened: Vec<(String, String)>,
    /// The action brought a different app to the front.
    pub other_app: bool,
    /// The same two, seen since the previous action returned. Nothing says
    /// which action caused them.
    pub earlier_opened: Vec<(String, String)>,
    pub earlier_other_app: bool,
    /// The caller asked not to wait for the report.
    pub deferred: bool,
}

impl Changes {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}
