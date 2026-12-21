// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Typed gestures for the in-process script adapter only. They carry no
//! target, session, route, or consent. The ordinary browser tools still
//! authorize, lock, revalidate, hit-test/focus, and record the operation.
//! There are deliberately no extra fields on the public tool schemas.

use anyhow::{bail, ensure, Result};
use serde_json::{json, Value};
use std::future::Future;

#[derive(Clone, Debug)]
pub struct ScriptInput(Gesture);

#[derive(Clone, Debug)]
enum Gesture {
    Click {
        button: &'static str,
        count: u8,
        modifiers: u8,
    },
    Key(Value),
}

tokio::task_local! { static INPUT: ScriptInput; }

fn modifier(s: &str) -> Result<u8> {
    match s.trim().to_ascii_lowercase().as_str() {
        "alt" | "option" => Ok(1),
        "ctrl" | "control" => Ok(2),
        "cmd" | "command" | "meta" | "super" => Ok(4),
        "shift" => Ok(8),
        _ => bail!("unknown modifier {s}"),
    }
}

impl ScriptInput {
    pub async fn scope<F: Future>(self, future: F) -> F::Output {
        INPUT.scope(self, future).await
    }

    #[cfg(any(target_os = "windows", test))]
    pub(crate) fn current() -> Option<Self> {
        INPUT.try_with(Clone::clone).ok()
    }

    pub fn click(options: &Value) -> Result<Self> {
        let button = match options.get("button") {
            None => "left",
            Some(v) if v == "left" => "left",
            Some(v) if v == "middle" => "middle",
            Some(v) if v == "right" => "right",
            _ => bail!("expected left, middle or right button"),
        };
        let count = options
            .get("count")
            .map_or(Some(1), Value::as_u64)
            .filter(|n| (1..=3).contains(n))
            .ok_or_else(|| anyhow::anyhow!("click count must be 1 to 3"))?
            as u8;
        let mut modifiers = 0;
        if let Some(v) = options.get("modifiers") {
            let list: Vec<String> = serde_json::from_value(v.clone())?;
            for m in list {
                modifiers |= modifier(&m)?;
            }
        }
        Ok(Self(Gesture::Click {
            button,
            count,
            modifiers,
        }))
    }

    /// Use the existing pointer tools (including their own admission and
    /// receipts) whenever they can represent a gesture without losing keys.
    pub fn pointer_action(&self) -> Option<&'static str> {
        match self.0 {
            Gesture::Click {
                button: "right",
                count: 1,
                modifiers: 0,
            } => Some("right_click"),
            Gesture::Click {
                button: "left",
                count: 2,
                modifiers: 0,
            } => Some("double_click"),
            _ => None,
        }
    }

    pub(super) fn current_click() -> (&'static str, u8, u8) {
        INPUT
            .try_with(|input| match input.0 {
                Gesture::Click {
                    button,
                    count,
                    modifiers,
                } => (button, count, modifiers),
                _ => ("left", 1, 0),
            })
            .unwrap_or(("left", 1, 0))
    }

    pub fn key(combo: &str) -> Result<Self> {
        let mut parts = combo.split('+').map(str::trim).rev();
        let last = parts.next().unwrap_or_default();
        let mut modifiers = 0;
        for m in parts {
            modifiers |= modifier(m)?;
        }
        let (key, code, number, text) = match last.to_ascii_lowercase().as_str() {
            "enter" | "return" => ("Enter", "Enter", 13, "\r"),
            "esc" | "escape" => ("Escape", "Escape", 27, ""),
            "tab" => ("Tab", "Tab", 9, ""),
            "backspace" => ("Backspace", "Backspace", 8, ""),
            "delete" => ("Delete", "Delete", 46, ""),
            "space" => (" ", "Space", 32, " "),
            "home" => ("Home", "Home", 36, ""),
            "end" => ("End", "End", 35, ""),
            "pageup" => ("PageUp", "PageUp", 33, ""),
            "pagedown" => ("PageDown", "PageDown", 34, ""),
            "left" | "arrowleft" => ("ArrowLeft", "ArrowLeft", 37, ""),
            "up" | "arrowup" => ("ArrowUp", "ArrowUp", 38, ""),
            "right" | "arrowright" => ("ArrowRight", "ArrowRight", 39, ""),
            "down" | "arrowdown" => ("ArrowDown", "ArrowDown", 40, ""),
            _ => {
                ensure!(
                    last.len() == 1 && last.as_bytes()[0].is_ascii_alphanumeric(),
                    "unsupported DOM key {last}"
                );
                let vk = last.as_bytes()[0].to_ascii_uppercase();
                let prefix = if vk.is_ascii_digit() { "Digit" } else { "Key" };
                let code = format!("{prefix}{}", char::from(vk));
                let key = if modifiers & 8 != 0 {
                    last.to_ascii_uppercase()
                } else {
                    last.to_ascii_lowercase()
                };
                return Ok(Self::key_event(&key, &code, vk, &key, modifiers));
            }
        };
        Ok(Self::key_event(key, code, number, text, modifiers))
    }

    fn key_event(key: &str, code: &str, vk: u8, text: &str, modifiers: u8) -> Self {
        let mut event = json!({"key":key,"code":code,"modifiers":modifiers,
            "windowsVirtualKeyCode":vk,"nativeVirtualKeyCode":vk});
        if modifiers & 7 == 0 && !text.is_empty() {
            event["text"] = json!(text)
        }
        Self(Gesture::Key(event))
    }

    pub(super) fn current_key() -> Option<Value> {
        INPUT
            .try_with(|input| match &input.0 {
                Gesture::Key(event) => Some(event.clone()),
                _ => None,
            })
            .ok()
            .flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn scope_does_not_change_legacy_input() {
        assert_eq!(
            ScriptInput::click(&json!({"count":2}))
                .unwrap()
                .pointer_action(),
            Some("double_click")
        );
        assert_eq!(
            ScriptInput::click(&json!({"button":"right"}))
                .unwrap()
                .pointer_action(),
            Some("right_click")
        );
        let click =
            ScriptInput::click(&json!({"button":"middle","modifiers":["Ctrl","Shift"],"count":3}))
                .unwrap();
        assert!(click.pointer_action().is_none());
        click
            .scope(async {
                assert_eq!(ScriptInput::current_click(), ("middle", 3, 10));
                assert!(ScriptInput::current_key().is_none());
            })
            .await;
        assert_eq!(ScriptInput::current_click(), ("left", 1, 0));
        ScriptInput::key("Ctrl+A")
            .unwrap()
            .scope(async {
                let k = ScriptInput::current_key().unwrap();
                assert_eq!(k["modifiers"], 2);
                assert_eq!(k["code"], "KeyA");
                assert!(k.get("text").is_none());
            })
            .await;
        assert!(ScriptInput::current_key().is_none());
        assert!(ScriptInput::key("Ctrl+").is_err());
        assert!(ScriptInput::click(&json!({"modifiers":["unknown"]})).is_err());
        assert!(ScriptInput::click(&json!({"count":4})).is_err());
    }
}
