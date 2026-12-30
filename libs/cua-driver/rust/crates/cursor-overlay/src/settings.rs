// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The one saved cursor setting, `cursor.badges` in
//! `~/.cua-driver/config.json`, and the `set_config` hook that writes it. A
//! write applies at once to cursors already on screen.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};

use serde_json::{json, Map, Value};

pub const BADGES_KEY: &str = "cursor.badges";

/// When a cursor shows its session's name.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BadgeMode {
    /// While two or more agent cursors are on screen.
    #[default]
    Minimal,
    Verbose,
    Off,
}

impl BadgeMode {
    const ALL: [Self; 3] = [Self::Minimal, Self::Verbose, Self::Off];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Minimal => "minimal",
            Self::Verbose => "verbose",
            Self::Off => "off",
        }
    }
}

/// Unit tests never read the user's file: the mode stays at its default until
/// [`load`] or a `set_config` write.
static ACTIVE: AtomicU8 = AtomicU8::new(0);

/// The mode cursors paint with now.
pub fn badges() -> BadgeMode {
    BadgeMode::ALL[usize::from(ACTIVE.load(Ordering::Relaxed))]
}

fn activate(mode: BadgeMode) {
    ACTIVE.store(mode as u8, Ordering::Relaxed);
    crate::OVERLAY.wake();
}

/// Load the saved mode at startup.
pub fn load() {
    activate(saved());
}

fn config_path() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(|home| PathBuf::from(home).join(".cua-driver").join("config.json"))
}

fn saved() -> BadgeMode {
    config_path().map(|path| read(&path)).unwrap_or_default()
}

/// `null` and `"default"` mean the built-in default.
fn parse(value: &Value) -> Result<Option<BadgeMode>, String> {
    if value.is_null() || value == "default" {
        return Ok(None);
    }
    let name = value.as_str().unwrap_or_default().trim();
    BadgeMode::ALL
        .into_iter()
        .find(|mode| mode.as_str().eq_ignore_ascii_case(name))
        .map(Some)
        .ok_or_else(|| {
            let allowed = BadgeMode::ALL.map(BadgeMode::as_str).join(", ");
            format!("{BADGES_KEY} must be one of {allowed} or default, got {value}")
        })
}

fn read_config(path: &Path) -> Map<String, Value> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn read(path: &Path) -> BadgeMode {
    let config = read_config(path);
    let Some(value) = config.get("cursor").and_then(|c| c.get("badges")) else {
        return BadgeMode::default();
    };
    parse(value)
        .unwrap_or_else(|error| {
            tracing::warn!("ignoring the saved value: {error}");
            None
        })
        .unwrap_or_default()
}

/// Save one write, keeping every other key in the file.
fn write(path: &Path, value: &Value) -> Result<BadgeMode, String> {
    let mode = parse(value)?;
    cua_driver_core::config_file::update_at(path, |config| {
        let mut cursor = match config.remove("cursor") {
            Some(Value::Object(cursor)) => cursor,
            _ => Map::new(),
        };
        match mode {
            Some(mode) => cursor.insert("badges".into(), mode.as_str().into()),
            None => cursor.remove("badges"),
        };
        if !cursor.is_empty() {
            config.insert("cursor".into(), cursor.into());
        }
    })
    .map_err(|error| format!("failed to save {BADGES_KEY}: {error}"))?;
    Ok(mode.unwrap_or_default())
}

/// The cursor part of `get_config` and `set_config` on every platform.
pub struct SavedCursorDefaults;

impl cua_driver_core::config_tools::CursorDefaults for SavedCursorDefaults {
    fn properties(&self) -> Map<String, Value> {
        let property = json!({
            "type": "string",
            "enum": ["minimal", "verbose", "off", "default"],
            "description": "When an agent cursor shows its session name. minimal (default): while two or more agent cursors are on screen. verbose: always. off: never. Applies immediately to every cursor."
        });
        Map::from_iter([(BADGES_KEY.to_owned(), property)])
    }

    fn saved(&self) -> Value {
        json!({"badges": saved().as_str()})
    }

    fn apply(
        &self,
        args: &Value,
        _saved: &mut Vec<String>,
        immediate: &mut Vec<String>,
    ) -> Result<(), String> {
        if let Some(value) = args.get(BADGES_KEY) {
            let path = config_path().ok_or("$HOME is not set")?;
            let mode = write(&path, value)?;
            activate(mode);
            immediate.push(format!("{BADGES_KEY}={}", mode.as_str()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_parse_and_name_the_allowed_ones() {
        assert_eq!(parse(&json!("VERBOSE")), Ok(Some(BadgeMode::Verbose)));
        assert_eq!(parse(&json!("default")), Ok(None));
        assert_eq!(parse(&Value::Null), Ok(None));
        for bad in [json!("loud"), json!(true)] {
            assert!(parse(&bad).unwrap_err().contains("minimal, verbose, off"));
        }
        for (index, mode) in BadgeMode::ALL.into_iter().enumerate() {
            assert_eq!(mode as usize, index, "the stored index names the mode");
        }
    }

    #[test]
    fn a_write_keeps_the_rest_of_the_file() {
        let dir = std::env::temp_dir().join(format!("cua-cursor-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("config.json");
        assert_eq!(read(&path), BadgeMode::Minimal);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, r#"{"telemetry": false, "cursor": {"other": 1}}"#).unwrap();

        assert_eq!(write(&path, &json!("verbose")), Ok(BadgeMode::Verbose));
        assert_eq!(read(&path), BadgeMode::Verbose);
        assert!(write(&path, &json!("loud")).is_err());
        assert_eq!(
            read(&path),
            BadgeMode::Verbose,
            "a bad write changes nothing"
        );
        assert_eq!(write(&path, &json!("default")), Ok(BadgeMode::Minimal));
        let left = Value::Object(read_config(&path));
        assert_eq!(left, json!({"telemetry": false, "cursor": {"other": 1}}));

        let broken = r#"{"telemetry": false,}"#;
        std::fs::write(&path, broken).unwrap();
        assert!(write(&path, &json!("verbose")).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), broken);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
