// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The exact text charged by a query is also the text returned to the caller.
//! Keep the established placement of values, names and state on each backend.

use super::{CheckedState, Node, Platform};
use std::fmt::{Arguments, Write};

#[derive(Default)]
struct Line {
    text: String,
    attributes: bool,
}

impl Line {
    fn attribute(&mut self, value: Arguments<'_>) {
        self.text.push_str(if self.attributes { " " } else { " [" });
        self.attributes = true;
        self.text.write_fmt(value).unwrap();
    }

    fn finish(mut self) -> String {
        if self.attributes {
            self.text.push(']');
        }
        self.text
    }
}

impl Node<'_> {
    /// Use the native name here. The structured label may fall back to the
    /// value, an identifier or help and would print the same text twice.
    pub fn markdown(&self, platform: Platform, name: Option<&str>, help: Option<&str>) -> String {
        let mut row = Line::default();
        let text = &mut row.text;
        let indexed = self.index.is_some();
        let ax = platform == Platform::Macos;
        let uia = platform == Platform::Windows;
        let atspi = platform == Platform::Linux;
        if let Some(index) = self.index {
            write!(text, "- [{index}] {}", self.role).unwrap();
        } else {
            write!(text, "- {}", self.role).unwrap();
        }
        if let Some(name) = name {
            if atspi && !indexed {
                text.push_str(" =");
            }
            write!(text, " \"{name}\"").unwrap();
        }
        if ax || (uia && !indexed) {
            if let Some(value) = self.value {
                write!(text, " = \"{value}\"").unwrap();
            }
        }
        if let Some(description) = self
            .description
            .filter(|d| !d.is_empty() && Some(*d) != name)
        {
            if atspi {
                write!(text, " (description \"{description}\")").unwrap();
            } else {
                write!(text, " ({description})").unwrap();
            }
        }
        if atspi {
            if let Some(value) = self.value() {
                write!(text, " value=\"{value}\"").unwrap();
            }
            if let Some(checked) = self.checked {
                text.push_str(match checked {
                    CheckedState::Checked => " checked=true",
                    CheckedState::Unchecked => " checked=false",
                    CheckedState::Mixed => " checked=mixed",
                });
            }
            if let Some(expanded) = self.expanded {
                write!(text, " expanded={expanded}").unwrap();
            }
        }
        if uia && indexed {
            if let Some(value) = self.value {
                row.attribute(format_args!("value=\"{value}\""));
            }
        }
        if let Some(id) = self
            .automation_id
            .filter(|id| uia || (indexed && !id.trim().is_empty()))
        {
            row.attribute(format_args!("id={id}"));
        }
        if let Some(help) = help.filter(|_| indexed || ax) {
            row.attribute(format_args!("help=\"{help}\""));
        }
        if let Some(placeholder) = self.placeholder.filter(|_| indexed) {
            row.attribute(format_args!("placeholder=\"{placeholder}\""));
        }
        if self.enabled == Some(false) && (indexed || uia) {
            row.attribute(format_args!("enabled=false"));
        }
        if uia {
            if let Some(selected) = self.selected {
                row.attribute(format_args!("selected={selected}"));
            }
            if self.is_password == Some(true) {
                row.attribute(format_args!("password"));
            }
        }
        if indexed {
            // AX advertises these generic actions on nearly every web node.
            // The full native list remains available in structured elements.
            let mut actions = self
                .actions
                .iter()
                .filter(|a| !ax || !matches!(a.as_str(), "AXShowMenu" | "AXScrollToVisible"))
                .peekable();
            if atspi || actions.peek().is_some() {
                row.attribute(format_args!("actions=["));
                for (i, action) in actions.enumerate() {
                    if i > 0 {
                        row.text.push(',');
                    }
                    if ax {
                        row.text
                            .push_str(&action.strip_prefix("AX").unwrap_or(action).to_lowercase());
                    } else {
                        row.text.push_str(action);
                    }
                }
                row.text.push(']');
            }
            if !self.custom_actions.is_empty() {
                row.attribute(format_args!("custom_actions=["));
                for (i, action) in self.custom_actions.iter().enumerate() {
                    if i > 0 {
                        row.text.push(',');
                    }
                    row.text.push_str(
                        &serde_json::to_string(&action.name).expect("string serialization"),
                    );
                }
                row.text.push(']');
            }
        }
        row.finish()
    }
}
