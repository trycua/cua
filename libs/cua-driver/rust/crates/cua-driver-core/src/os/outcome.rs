// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What became of input that went out. Native code names the route, the
//! evidence and what it noticed; core knows what was asked, and `wire` writes
//! both down.

use super::{Click, Drag, Hover, Key, Scroll, Text};
use crate::{
    action_record::{
        ActionEffect, ActionEscalation, ActionEvidence, ActionExecutionRecord, ActionTransport,
        ActualDelivery, EscalationKind, EvidenceKind, RequestedDelivery,
    },
    os::{Input, Os},
};
use std::{borrow::Cow, collections::BTreeMap, fmt};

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
    /// What the caller should know beside what was done, as whole sentences.
    pub notes: Vec<Cow<'static, str>>,
    /// Optional raw pixels to publish after the text.
    pub image: Option<crate::image_utils::RgbaFrame>,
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
    Button(super::Hold, String),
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

impl From<&Click> for Did {
    fn from(action: &Click) -> Self {
        if let Some(hold) = action.hold {
            return Did::Button(hold, action.button.clone());
        }
        Did::Click {
            button: action.button.clone(),
            count: action.count,
            modifiers: action.modifiers.clone(),
        }
    }
}

impl From<&Hover> for Did {
    fn from(_: &Hover) -> Self {
        Did::Hover
    }
}

impl From<&Drag> for Did {
    fn from(action: &Drag) -> Self {
        Did::Drag {
            to: action.path.end(),
            button: action.button.clone(),
            modifiers: action.modifiers.clone(),
        }
    }
}

impl From<&Scroll> for Did {
    fn from(action: &Scroll) -> Self {
        Did::Scroll {
            direction: action.direction.as_str(),
            by: action.by.as_str(),
            amount: action.amount,
        }
    }
}

impl From<&Key> for Did {
    fn from(action: &Key) -> Self {
        let mut chord = action.modifiers.clone();
        chord.push(action.key.clone());
        Did::Key(chord.join("+"))
    }
}

impl From<&Text> for Did {
    fn from(action: &Text) -> Self {
        Did::Text {
            chars: action.text.chars().count(),
        }
    }
}

impl From<&String> for Did {
    fn from(action: &String) -> Self {
        Did::Value(action.clone())
    }
}

impl<B: Os, T> Input<B, T> {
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

    pub fn note(mut self, note: impl Into<Cow<'static, str>>) -> Self {
        self.notes.push(note.into());
        self
    }

    /// [`Self::note`], if there is one.
    pub fn noted(mut self, note: Option<impl Into<Cow<'static, str>>>) -> Self {
        self.notes.extend(note.map(Into::into));
        self
    }

    pub fn image(mut self, frame: crate::image_utils::RgbaFrame) -> Self {
        self.image = Some(frame);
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

/// `App ("Title", "Other"); App`
fn by_app(opened: &[(String, String)]) -> String {
    let mut apps: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for (app, title) in opened {
        let titles = apps.entry(app).or_default();
        if !title.is_empty() {
            titles.push(format!("\"{title}\""));
        }
    }
    let app = |(app, titles): (&str, Vec<String>)| match titles.as_slice() {
        [] => app.to_owned(),
        titles => format!("{app} ({})", titles.join(", ")),
    };
    apps.into_iter().map(app).collect::<Vec<_>>().join("; ")
}

impl fmt::Display for Changes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.earlier_opened.is_empty() {
            let opened = by_app(&self.earlier_opened);
            write!(f, "New window(s) since the previous action: {opened}. ")?;
        } else if self.earlier_other_app {
            f.write_str("Another app came to the front since the previous action. ")?;
        }
        if self.deferred {
            f.write_str("Window changes were not waited for (post_action_wait \"none\").")
        } else if !self.opened.is_empty() {
            write!(f, "It opened new window(s): {}.", by_app(&self.opened))
        } else if self.other_app {
            f.write_str("It brought another app to the front.")
        } else {
            Ok(())
        }
    }
}

/// Sentences more than one OS has a use for.
pub mod notes {
    pub const STILL_RUNNING: &str =
        "The app had not returned yet; call get_window_state to see the result.";
    pub const SCREEN_LOCKED: &str =
        "The screen is locked: this went to the app's key window as it was before the lock.";
    pub const MENU_KEEPS_FOCUS: &str = "The target keeps the focus because a menu is open, and \
         giving the focus back would close it; call get_window_state to read it.";
    pub const SHOWS_LATER: &str = "The page took the text but does not show it yet: read the \
         field before typing it again.";
    pub const TERMINAL: &str = "A terminal shows what it was sent; read the screen for its answer.";
    pub const CURSOR_ONLY: &str = "Only the drawn cursor moved: the app saw no hover.";
    pub const NOTHING_CHANGED: &str = "Nothing visible changed.";

    pub fn not_committed(why: &str) -> String {
        format!("The app may not have taken the value: {why}.")
    }

    pub fn menu_open(items: &[String]) -> String {
        match items {
            [] => "Its menu is open; call get_window_state to read it.".to_owned(),
            items => format!("Its menu is open: {}.", items.join(", ")),
        }
    }

    pub fn reads_back(value: &str) -> String {
        format!("It now reads {value:?}.")
    }
}
