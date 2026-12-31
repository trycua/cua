// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Evidence from two reads of one retained AX element. Notifications merely
//! schedule the second read. The caller never resolves the target again.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Action {
    Press,
    Key,
    /// An existing native button's adjacent display, never web content.
    Display,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct State<W> {
    pub window: W,
    pub role: String,
    pub value: Option<String>,
    pub selected: Option<bool>,
    pub title: Option<String>,
    pub description: Option<String>,
}

pub(crate) fn supports_press(role: &str) -> bool {
    matches!(
        role,
        "AXButton"
            | "AXCheckBox"
            | "AXRadioButton"
            | "AXSwitch"
            | "AXPopUpButton"
            | "AXMenuButton"
            | "AXMenuItem"
    )
}

pub(crate) fn is_text_entry_role(role: &str) -> bool {
    matches!(
        role,
        "AXTextField"
            | "AXTextArea"
            | "AXSecureTextField"
            | "AXSearchField"
            | "AXComboBox"
            | "AXDateField"
            | "AXTimeField"
    )
}

/// A changing playback position, even in a button caption, is not a press.
fn changed_text(before: &str, now: &str) -> bool {
    let (before, now) = (before.trim(), now.trim());
    if before.is_empty() || now.is_empty() || before == now {
        return false;
    }
    let timestamp = |s: &str| {
        s.as_bytes()
            .windows(3)
            .any(|w| w[0].is_ascii_digit() && w[1] == b':' && w[2].is_ascii_digit())
    };
    // When a clock rolls over an hour the number of separators can change.
    let non_clock = |c: &char| !c.is_ascii_digit() && !matches!(c, ':' | '.');
    !(timestamp(before) || timestamp(now))
        || !before
            .chars()
            .filter(non_clock)
            .eq(now.chars().filter(non_clock))
}

/// A radio turning off was another radio's press.
pub(crate) fn toggle_press_shows(role: &str, before: &str, now: &str) -> bool {
    changed_text(before, now) && (role != "AXRadioButton" || now == "1")
}

impl<W: PartialEq> State<W> {
    pub(crate) fn same_scope(&self, now: &Self) -> bool {
        self.window == now.window && self.role == now.role
    }

    /// An absent or empty attribute can never serve as a baseline.
    pub(crate) fn accepts_press(&self) -> bool {
        supports_press(&self.role)
            && (self.selected.is_some()
                || [&self.title, &self.description, &self.value]
                    .into_iter()
                    .any(|v| v.as_ref().is_some_and(|s| !s.trim().is_empty())))
    }

    /// A focused slider or static label can tick without any keyboard input.
    pub(crate) fn accepts_key(&self) -> bool {
        let role = self.role.as_str();
        (self.value.is_some()
            && (is_text_entry_role(role)
                || matches!(role, "AXCheckBox" | "AXRadioButton" | "AXSwitch")))
            || (self.selected.is_some()
                && (supports_press(role)
                    || matches!(role, "AXRow" | "AXCell" | "AXListItem" | "AXTab")))
    }

    pub(crate) fn changed(&self, now: &Self, action: Action) -> bool {
        if !self.same_scope(now) {
            return false;
        }
        let role = self.role.as_str();
        let values = self.value.as_deref().zip(now.value.as_deref());
        let selected = matches!((self.selected, now.selected), (Some(a), Some(b)) if a != b);
        match action {
            Action::Display => {
                return role == "AXStaticText" && values.is_some_and(|(a, b)| changed_text(a, b))
            }
            Action::Press if !self.accepts_press() => return false,
            Action::Key if !self.accepts_key() => return false,
            // Editing can insert the first space or delete the last character.
            Action::Key if is_text_entry_role(role) => return values.is_some_and(|(a, b)| a != b),
            Action::Key if !matches!(role, "AXCheckBox" | "AXRadioButton" | "AXSwitch") => {
                return selected
            }
            _ => {}
        }
        let value = values.is_some_and(|(a, b)| toggle_press_shows(role, a, b));
        if role == "AXRadioButton"
            && ((selected && now.selected == Some(false))
                || values.is_some_and(|(a, b)| a != b && b == "0"))
        {
            return false;
        }
        let label = |a: &Option<String>, b: &Option<String>| {
            a.as_deref()
                .zip(b.as_deref())
                .is_some_and(|(a, b)| changed_text(a, b))
        };
        selected
            || value
            || (action == Action::Press
                && (label(&self.title, &now.title) || label(&self.description, &now.description)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn control(role: &str) -> State<u32> {
        State {
            window: 7,
            role: role.into(),
            ..Default::default()
        }
    }

    #[test]
    fn a_press_can_relabel_the_same_button_in_either_attribute() {
        let mut before = control("AXButton");
        before.title = Some("Pause".into());
        before.description = Some("Mute".into());
        let mut after = before.clone();
        after.title = Some("Play".into());
        assert!(before.changed(&after, Action::Press));
        assert!(!before.changed(&after, Action::Key));
        after.title = before.title.clone();
        after.description = Some("Unmute".into());
        assert!(before.changed(&after, Action::Press));
        after.window = 8;
        assert!(!before.changed(&after, Action::Press));
        after.window = before.window;
        after.role = "AXMenuItem".into();
        assert!(!before.changed(&after, Action::Press));
    }

    #[test]
    fn missing_empty_unchanged_or_ticking_attributes_are_not_a_press() {
        assert!(!control("AXButton").accepts_press());
        for (a, b) in [
            (None, Some("Play")),
            (Some("Pause"), None),
            (Some(""), Some("")),
            (Some("  "), Some("Play")),
            (Some("Pause"), Some("")),
            (Some("Pause"), Some("Pause")),
            (Some("Pause "), Some("Pause")),
            (Some("0:12"), Some("0:13")),
            (Some("59:59"), Some("1:00:00")),
            (Some("Pause 0:59 / 3:00"), Some("Pause 1:00 / 3:00")),
        ] {
            let state = |s: Option<&str>| State {
                title: s.map(str::to_owned),
                description: s.map(str::to_owned),
                value: s.map(str::to_owned),
                ..control("AXButton")
            };
            assert!(
                !state(a).changed(&state(b), Action::Press),
                "{a:?} -> {b:?}"
            );
        }
        assert!(changed_text("Pause 0:12", "Play 0:13"));
    }

    #[test]
    fn selection_or_value_must_change_on_a_pressable_control() {
        for role in [
            "AXButton",
            "AXCheckBox",
            "AXSwitch",
            "AXPopUpButton",
            "AXMenuButton",
            "AXMenuItem",
            "AXRadioButton",
        ] {
            let mut before = control(role);
            let mut after = before.clone();
            after.selected = Some(true);
            assert!(!before.changed(&after, Action::Press));
            before.selected = Some(false);
            assert!(before.changed(&after, Action::Press), "{role}");
            assert_eq!(
                after.changed(&before, Action::Press),
                role != "AXRadioButton"
            );
            after.selected = before.selected;
            before.value = Some("0".into());
            after.value = Some("1".into());
            assert!(before.changed(&after, Action::Press), "{role}");
            assert_eq!(
                after.changed(&before, Action::Press),
                role != "AXRadioButton"
            );
        }
        assert!(toggle_press_shows("AXCheckBox", "2", "1"));
    }

    #[test]
    fn a_scrubber_or_passive_display_cannot_acknowledge_space_or_a_press() {
        for role in [
            "AXSlider",
            "AXProgressIndicator",
            "AXStaticText",
            "AXWebArea",
            "AXLink",
            "AXGroup",
        ] {
            let mut before = control(role);
            before.value = Some("12".into());
            before.title = Some("Pause".into());
            let mut after = before.clone();
            after.value = Some("13".into());
            after.title = Some("Play".into());
            assert!(!before.accepts_key(), "{role}");
            assert!(!before.changed(&after, Action::Key), "{role}");
            assert!(!before.changed(&after, Action::Press), "{role}");
        }
        let mut field = control("AXTextField");
        field.value = Some(String::new());
        let mut edited = field.clone();
        edited.value = Some(" ".into());
        assert!(field.changed(&edited, Action::Key));
        assert!(edited.changed(&field, Action::Key));
        assert!(!field.changed(&edited, Action::Press));
    }

    #[test]
    fn native_display_evidence_is_scoped_and_excludes_clocks() {
        let display = |v: &str| State {
            value: Some(v.into()),
            ..control("AXStaticText")
        };
        let before = display("counter=0");
        let mut after = display("counter=1");
        assert!(before.changed(&after, Action::Display));
        assert!(!after.changed(&after, Action::Display));
        after.window = 8;
        assert!(!before.changed(&after, Action::Display));
        assert!(!display("10:59:59").changed(&display("11:00:00"), Action::Display));
    }
}
