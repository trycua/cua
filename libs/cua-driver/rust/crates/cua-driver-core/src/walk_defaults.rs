// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Saved defaults for the `get_window_state` walk budget (#6345).
//!
//! Node, depth and timeout defaults live in
//! `~/.cua-driver/config.json` as `{"get_window_state": {"max_elements": N}}`.
//! A plain read (no `query`, no `full_output`) that omits the argument uses the
//! saved value in place of the built-in default; an argument passed on the call
//! always wins. See [`crate::window_state_view::ViewOptions::max_elements`].
//!
//! The timeout applies to every walk, including the first read, queries and full output.
//! A saved node or depth limit may not exceed the platform walk cap, the budget a
//! `full_output` read uses, so a default read is never larger than a full one.
//! A per-call argument is not bounded by it.

use crate::tool_schema::{TIMEOUT_MS_DEFAULT, TIMEOUT_MS_MAX, TIMEOUT_MS_MIN};
use serde_json::{json, Map, Value};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

pub const MAX_ELEMENTS_KEY: &str = "get_window_state.max_elements";
pub const MAX_DEPTH_KEY: &str = "get_window_state.max_depth";
pub const TIMEOUT_KEY: &str = "get_window_state.timeout_ms";
const SECTION: &str = "get_window_state";
const KEYS: [&str; 3] = [MAX_ELEMENTS_KEY, MAX_DEPTH_KEY, TIMEOUT_KEY];

/// A platform walker's own caps: the budget a `full_output` read uses.
/// `max_depth: None` means the walker has no depth cap (Linux).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WalkLimits {
    pub max_elements: usize,
    pub max_depth: Option<usize>,
}

/// The saved defaults; `None` means nothing is saved for that key.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WalkDefaults {
    pub max_elements: Option<usize>,
    pub timeout_ms: Option<usize>,
    pub max_depth: Option<usize>,
}

fn field(key: &str) -> &str {
    key.trim_start_matches("get_window_state.")
}

fn bounds(key: &str, limits: WalkLimits) -> (usize, Option<usize>) {
    match key {
        MAX_ELEMENTS_KEY => (1, Some(limits.max_elements)),
        MAX_DEPTH_KEY => (1, limits.max_depth),
        TIMEOUT_KEY => (TIMEOUT_MS_MIN as usize, Some(TIMEOUT_MS_MAX as usize)),
        _ => unreachable!("unknown walk key"),
    }
}

/// Accept a whole number within bounds or zero, null or "default" to clear.
fn parse(key: &str, value: &Value, limits: WalkLimits) -> Result<Option<usize>, String> {
    let (min, max) = bounds(key, limits);
    let range = match max {
        Some(max) => format!("a whole number from {min} to {max}"),
        None => "a whole number of at least 1".to_owned(),
    };
    let invalid = || format!("{key} must be {range}, or 0 or default to clear it; got {value}");
    match value {
        Value::Null => Ok(None),
        Value::String(text) if text.trim().eq_ignore_ascii_case("default") => Ok(None),
        Value::Number(number) => {
            let n = number
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(invalid)?;
            if n != 0 && (n < min || max.is_some_and(|max| n > max)) {
                return Err(invalid());
            }
            Ok(Some(n).filter(|&n| n > 0))
        }
        _ => Err(invalid()),
    }
}

impl WalkDefaults {
    /// A saved budget replaces both the normal and first-snapshot defaults.
    pub fn resolve_timeout(self, requested: Option<u64>, first_read: Option<u64>) -> u64 {
        requested
            .or(self.timeout_ms.map(|ms| ms as u64))
            .or(first_read)
            .unwrap_or(TIMEOUT_MS_DEFAULT)
            .clamp(TIMEOUT_MS_MIN, TIMEOUT_MS_MAX)
    }

    fn slot(&mut self, key: &str) -> &mut Option<usize> {
        match key {
            MAX_ELEMENTS_KEY => &mut self.max_elements,
            MAX_DEPTH_KEY => &mut self.max_depth,
            TIMEOUT_KEY => &mut self.timeout_ms,
            _ => unreachable!("unknown walk key"),
        }
    }
}

/// Read the saved defaults from `path`. A missing file or a value that is out
/// of range for `limits` reads as unset; a bad value is logged, never fatal.
pub fn load_from(path: &Path, limits: WalkLimits) -> WalkDefaults {
    let section = std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|json| json.get(SECTION).cloned());
    let mut defaults = WalkDefaults::default();
    for key in KEYS {
        if let Some(value) = section.as_ref().and_then(|s| s.get(field(key))) {
            match parse(key, value, limits) {
                Ok(n) => *defaults.slot(key) = n,
                Err(error) => tracing::warn!("ignoring saved {error}"),
            }
        }
    }
    defaults
}

/// Validate and persist the walk keys present in `args` to `path`, keeping
/// every other key in the file. Nothing is written when any value is invalid.
/// Returns the saved defaults and the keys written.
pub fn set_at(
    path: &Path,
    args: &Value,
    limits: WalkLimits,
) -> Result<(WalkDefaults, Vec<&'static str>), String> {
    let mut updates = Vec::new();
    for key in KEYS {
        if let Some(value) = args.get(key) {
            updates.push((key, parse(key, value, limits)?));
        }
    }
    if updates.is_empty() {
        return Ok((load_from(path, limits), Vec::new()));
    }
    let mut keys = Vec::new();
    crate::config_file::update_at(path, |config| {
        let mut section = match config.remove(SECTION) {
            Some(Value::Object(section)) => section,
            _ => Map::new(),
        };
        for (key, value) in updates {
            match value {
                Some(n) => section.insert(field(key).into(), json!(n)),
                None => section.remove(field(key)),
            };
            keys.push(key);
        }
        if !section.is_empty() {
            config.insert(SECTION.into(), section.into());
        }
    })
    .map_err(|error| format!("failed to persist get_window_state defaults: {error}"))?;
    Ok((load_from(path, limits), keys))
}

// Process-wide saved defaults every `get_window_state` reads. They start
// unset so unit tests never read the user's file; each platform loads them
// when it builds its tool state and on every config write. 0 means unset.
static MAX_ELEMENTS: AtomicUsize = AtomicUsize::new(0);
static TIMEOUT_MS: AtomicUsize = AtomicUsize::new(0);
static MAX_DEPTH: AtomicUsize = AtomicUsize::new(0);

/// The saved defaults `get_window_state` uses right now.
pub fn active() -> WalkDefaults {
    let read = |slot: &AtomicUsize| Some(slot.load(Ordering::Relaxed)).filter(|&n| n > 0);
    WalkDefaults {
        max_elements: read(&MAX_ELEMENTS),
        max_depth: read(&MAX_DEPTH),
        timeout_ms: read(&TIMEOUT_MS),
    }
}

fn set_active(defaults: WalkDefaults) {
    MAX_ELEMENTS.store(defaults.max_elements.unwrap_or(0), Ordering::Relaxed);
    TIMEOUT_MS.store(defaults.timeout_ms.unwrap_or(0), Ordering::Relaxed);
    MAX_DEPTH.store(defaults.max_depth.unwrap_or(0), Ordering::Relaxed);
}

/// Load `~/.cua-driver/config.json` into the process-wide value.
pub fn load_active(limits: WalkLimits) -> WalkDefaults {
    let defaults = crate::config_file::default_config_path()
        .map(|path| load_from(&path, limits))
        .unwrap_or_default();
    set_active(defaults);
    defaults
}

/// Validate the walk-default keys in a `set_config` call without writing
/// anything. `set_config` runs this before any other key is saved, so a
/// refused value refuses the whole call.
pub fn check_config_args(args: &Value, limits: WalkLimits) -> Result<(), String> {
    for key in KEYS {
        if let Some(value) = args.get(key) {
            parse(key, value, limits)?;
        }
    }
    Ok(())
}

/// Apply the walk-default writes in a `set_config` call: validate, persist,
/// and switch `get_window_state` at once. Returns `key=value` for each key
/// written.
pub fn apply_config_args(args: &Value, limits: WalkLimits) -> Result<Vec<String>, String> {
    if !KEYS.iter().any(|key| args.get(*key).is_some()) {
        return Ok(Vec::new());
    }
    let path =
        crate::config_file::default_config_path().ok_or_else(|| "$HOME is not set".to_string())?;
    let (mut defaults, keys) = set_at(&path, args, limits)?;
    set_active(defaults);
    Ok(keys
        .into_iter()
        .map(|key| match *defaults.slot(key) {
            Some(n) => format!("{key}={n}"),
            None => format!("{key}=default"),
        })
        .collect())
}

/// The `get_window_state` object of `get_config`: the budget a plain read
/// that omits the argument walks with, and what is saved.
pub fn config_json(limits: WalkLimits) -> Value {
    let saved = active();
    json!({
        "max_elements": saved.max_elements.unwrap_or(
            crate::window_state_view::DEFAULT_MAX_ELEMENTS.min(limits.max_elements)
        ),
        "max_depth": saved.max_depth.or(limits.max_depth),
        "timeout_ms": saved.resolve_timeout(None, None),
        "saved": {
            "timeout_ms": saved.timeout_ms,
            "max_elements": saved.max_elements,
            "max_depth": saved.max_depth,
        },
    })
}

/// Input-schema properties to merge into each platform's `set_config` tool.
pub fn config_schema_properties(limits: WalkLimits) -> Map<String, Value> {
    let mut properties = Map::new();
    properties.insert(
        MAX_ELEMENTS_KEY.to_owned(),
        json!({
            "type": "integer",
            "minimum": 0,
            "maximum": limits.max_elements,
            "description": format!(
                "Saved get_window_state node budget for reads that omit max_elements and pass no \
                 query or full_output: 1 to {} (the full_output budget), or 0 to clear it and \
                 use {}. A max_elements passed on the call always wins. \
                 Saved to ~/.cua-driver/config.json and applied at once.",
                limits.max_elements,
                crate::window_state_view::DEFAULT_MAX_ELEMENTS.min(limits.max_elements),
            ),
        }),
    );
    let depth_range = match limits.max_depth {
        Some(max) => format!("1 to {max}"),
        None => "1 or more".to_owned(),
    };
    let depth_default = match limits.max_depth {
        Some(max) => max.to_string(),
        None => "no depth cap".to_owned(),
    };
    let mut depth = json!({
        "type": "integer",
        "minimum": 0,
        "description": format!(
            "Saved get_window_state depth cap for reads that omit max_depth and pass no query or \
             full_output: {depth_range}, or 0 to clear it and use \
             {depth_default}. A max_depth passed on the call always wins. Saved to \
             ~/.cua-driver/config.json and applied at once."
        ),
    });
    if let Some(max) = limits.max_depth {
        depth["maximum"] = json!(max);
    }
    properties.insert(MAX_DEPTH_KEY.to_owned(), depth);
    properties.insert(
        TIMEOUT_KEY.to_owned(),
        json!({
            "type": "integer",
            "minimum": 0,
            "maximum": TIMEOUT_MS_MAX,
            "description": format!(
                "Save the tree walk budget in milliseconds ({TIMEOUT_MS_MIN} to {TIMEOUT_MS_MAX}, or 0 to clear). \
                 Applies immediately to every get_window_state read that omits timeout_ms, including \
                 the first read and run_steps observe. An explicit timeout_ms wins."
            ),
        }),
    );
    properties
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAC: WalkLimits = WalkLimits {
        max_elements: 2000,
        max_depth: Some(25),
    };
    const LINUX: WalkLimits = WalkLimits {
        max_elements: 5000,
        max_depth: None,
    };

    fn config_path(dir: &tempfile::TempDir) -> std::path::PathBuf {
        dir.path().join(".cua-driver").join("config.json")
    }

    #[test]
    fn saved_defaults_round_trip_and_keep_other_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"{"max_image_dimension": 1568}"#).unwrap();

        let (saved, keys) = set_at(
            &path,
            &json!({MAX_ELEMENTS_KEY: 800, MAX_DEPTH_KEY: 12}),
            MAC,
        )
        .unwrap();
        assert_eq!(keys, [MAX_ELEMENTS_KEY, MAX_DEPTH_KEY]);
        assert_eq!(
            saved,
            WalkDefaults {
                max_elements: Some(800),
                max_depth: Some(12),
                timeout_ms: None,
            }
        );
        let file: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            file,
            json!({
                "max_image_dimension": 1568,
                "get_window_state": {"max_elements": 800, "max_depth": 12},
            })
        );
        assert_eq!(load_from(&path, MAC), saved);
    }

    #[test]
    fn a_file_that_does_not_parse_is_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        for text in [r#"{"telemetry_enabled": false,}"#, "[1]"] {
            std::fs::write(&path, text).unwrap();
            assert!(set_at(&path, &json!({MAX_ELEMENTS_KEY: 800}), MAC).is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        }
    }

    #[test]
    fn concurrent_writes_all_survive() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let start = std::sync::Barrier::new(3);
        for n in 1..=40 {
            std::thread::scope(|scope| {
                for key in KEYS {
                    let (path, start) = (&path, &start);
                    scope.spawn(move || {
                        start.wait();
                        set_at(path, &json!({key: n + 100}), LINUX).unwrap();
                    });
                }
            });
            let saved = Some(n + 100);
            assert_eq!(
                load_from(&path, LINUX),
                WalkDefaults {
                    max_elements: saved,
                    timeout_ms: saved,
                    max_depth: saved,
                }
            );
        }
    }

    #[test]
    fn zero_default_and_null_clear_the_saved_value() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        set_at(
            &path,
            &json!({MAX_ELEMENTS_KEY: 800, MAX_DEPTH_KEY: 12}),
            MAC,
        )
        .unwrap();

        let (saved, _) = set_at(&path, &json!({MAX_ELEMENTS_KEY: "default"}), MAC).unwrap();
        assert_eq!(saved.max_elements, None);
        assert_eq!(saved.max_depth, Some(12));
        let (saved, _) = set_at(&path, &json!({MAX_DEPTH_KEY: null}), MAC).unwrap();
        assert_eq!(saved, WalkDefaults::default());
        set_at(&path, &json!({MAX_ELEMENTS_KEY: 800}), MAC).unwrap();
        let (saved, _) = set_at(&path, &json!({MAX_ELEMENTS_KEY: 0}), MAC).unwrap();
        assert_eq!(saved, WalkDefaults::default());
        let file: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(file, json!({}));
    }

    #[test]
    fn out_of_range_values_are_refused_and_nothing_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        set_at(&path, &json!({MAX_ELEMENTS_KEY: 800}), MAC).unwrap();
        let before = std::fs::read_to_string(&path).unwrap();

        for (args, error) in [
            (
                json!({MAX_ELEMENTS_KEY: 2001}),
                "get_window_state.max_elements must be a whole number from 1 to 2000, or 0 or default to clear it; got 2001",
            ),
            (
                json!({MAX_DEPTH_KEY: 26}),
                "get_window_state.max_depth must be a whole number from 1 to 25, or 0 or default to clear it; got 26",
            ),
            (
                json!({MAX_DEPTH_KEY: -1}),
                "get_window_state.max_depth must be a whole number from 1 to 25, or 0 or default to clear it; got -1",
            ),
            (
                json!({MAX_DEPTH_KEY: 2.5}),
                "get_window_state.max_depth must be a whole number from 1 to 25, or 0 or default to clear it; got 2.5",
            ),
            (
                json!({MAX_ELEMENTS_KEY: "lots"}),
                "get_window_state.max_elements must be a whole number from 1 to 2000, or 0 or default to clear it; got \"lots\"",
            ),
            (
                json!({TIMEOUT_KEY: 99}),
                "get_window_state.timeout_ms must be a whole number from 100 to 120000, or 0 or default to clear it; got 99",
            ),
            (
                json!({TIMEOUT_KEY: 120001}),
                "get_window_state.timeout_ms must be a whole number from 100 to 120000, or 0 or default to clear it; got 120001",
            ),
            // A valid key alongside an invalid one writes neither.
            (
                json!({MAX_ELEMENTS_KEY: 900, MAX_DEPTH_KEY: 30}),
                "get_window_state.max_depth must be a whole number from 1 to 25, or 0 or default to clear it; got 30",
            ),
        ] {
            assert_eq!(set_at(&path, &args, MAC).unwrap_err(), error);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        }
    }

    #[test]
    fn saved_timeout_replaces_both_budgets_until_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        for ms in [100, 120_000] {
            set_at(&path, &json!({TIMEOUT_KEY: ms}), LINUX).unwrap();
            let saved = load_from(&path, LINUX);
            for first_read in [None, Some(2_000), Some(4_000)] {
                assert_eq!(saved.resolve_timeout(None, first_read), ms);
                assert_eq!(saved.resolve_timeout(Some(750), first_read), 750);
            }
        }
        let (cleared, _) = set_at(&path, &json!({TIMEOUT_KEY: 0}), LINUX).unwrap();
        assert_eq!(cleared.resolve_timeout(None, None), TIMEOUT_MS_DEFAULT);
        assert_eq!(cleared.resolve_timeout(None, Some(2_000)), 2_000);
        assert_eq!(cleared.resolve_timeout(None, Some(4_000)), 4_000);
        assert_eq!(cleared.resolve_timeout(Some(750), Some(2_000)), 750);
        assert_eq!(cleared.resolve_timeout(Some(750), Some(4_000)), 750);
    }

    #[test]
    fn an_uncapped_platform_accepts_any_positive_depth() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let (saved, _) = set_at(&path, &json!({MAX_DEPTH_KEY: 200}), LINUX).unwrap();
        assert_eq!(saved.max_depth, Some(200));
        assert_eq!(
            set_at(&path, &json!({MAX_DEPTH_KEY: -3}), LINUX).unwrap_err(),
            "get_window_state.max_depth must be a whole number of at least 1, or 0 or default to clear it; got -3"
        );
    }

    #[test]
    fn a_saved_value_out_of_range_for_this_platform_reads_as_unset() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        set_at(
            &path,
            &json!({MAX_ELEMENTS_KEY: 4000, MAX_DEPTH_KEY: 40}),
            LINUX,
        )
        .unwrap();
        assert_eq!(load_from(&path, MAC), WalkDefaults::default());
        std::fs::write(&path, r#"{"get_window_state": {"max_elements": "x"}}"#).unwrap();
        assert_eq!(load_from(&path, MAC), WalkDefaults::default());
    }
}
