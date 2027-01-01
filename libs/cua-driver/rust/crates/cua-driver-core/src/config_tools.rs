// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Shared runtime settings. The overlay supplies its own saved preferences
//! so the driver core has no dependency on the renderer.

use crate::{
    config_file, image_defaults,
    protocol::ToolResult,
    walk_defaults::{self, WalkLimits},
    wire::{ToolDef, Wire},
};
use serde_json::{json, Map, Value};
use std::{
    collections::HashMap,
    sync::{Arc, RwLock},
};

const DIMENSION_KEY: &str = "max_image_dimension";

#[derive(Clone)]
pub struct DriverConfig {
    /// Long edge cap in pixels. Zero leaves the image at native size.
    pub max_image_dimension: u32,
    /// The platform's own cap, used while none is saved.
    default_dimension: u32,
}

impl DriverConfig {
    pub fn load(limits: WalkLimits, default_dimension: u32) -> Self {
        walk_defaults::load_active(limits);
        let max_image_dimension = config_file::read_config_value(DIMENSION_KEY)
            .and_then(|v| v.as_u64())
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(default_dimension);
        Self {
            max_image_dimension,
            default_dimension,
        }
    }
}

/// The cap a `set_config` call asks for. The inner `None` is "default", which
/// clears the saved cap as it does for the other settings.
fn requested_dimension(args: &Value) -> Result<Option<Option<u32>>, String> {
    let Some(value) = args.get(DIMENSION_KEY) else {
        return Ok(None);
    };
    if value == "default" {
        return Ok(Some(None));
    }
    value
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .map(|n| Some(Some(n)))
        .ok_or_else(|| {
            format!(
                "{DIMENSION_KEY} must be a whole number from 0 (native size) to {}, or default; \
                 got {value}",
                u32::MAX
            )
        })
}

/// Session-scoped screenshot overrides on hosts that support them. The public
/// label can be reused, so key overrides by the driver's lifecycle id.
#[derive(Default)]
pub struct SessionConfigRegistry {
    dimensions: std::sync::Mutex<HashMap<String, u32>>,
}

impl SessionConfigRegistry {
    fn set(&self, session: &str, dimension: u32) {
        let mut dimensions = self.dimensions.lock().unwrap();
        // End marks the session before clearing its override. Check under
        // this lock so a late write cannot undo the cleanup.
        if !crate::session::is_session_ended(session) {
            dimensions.insert(session.to_owned(), dimension);
        }
    }

    pub fn effective_max_image_dimension(
        &self,
        session: Option<&str>,
        global: &DriverConfig,
    ) -> u32 {
        session
            .and_then(|id| self.dimensions.lock().unwrap().get(id).copied())
            .unwrap_or(global.max_image_dimension)
    }

    pub fn clear(&self, session: &str) {
        self.dimensions.lock().unwrap().remove(session);
    }
}

pub trait CursorDefaults: Send + Sync {
    fn properties(&self) -> Map<String, Value>;
    fn saved(&self) -> Value;
    fn apply(
        &self,
        args: &Value,
        saved: &mut Vec<String>,
        immediate: &mut Vec<String>,
    ) -> Result<(), String>;
}

pub(crate) struct Settings {
    config: Arc<RwLock<DriverConfig>>,
    sessions: Option<Arc<SessionConfigRegistry>>,
    limits: WalkLimits,
    cursor: Box<dyn CursorDefaults>,
    enabled: Box<dyn Fn(&Value) -> bool + Send + Sync>,
}

pub fn register(
    registry: &mut Wire,
    config: Arc<RwLock<DriverConfig>>,
    sessions: Option<Arc<SessionConfigRegistry>>,
    limits: WalkLimits,
    cursor: impl CursorDefaults + 'static,
    enabled: impl Fn(&Value) -> bool + Send + Sync + 'static,
) {
    let mut properties = cursor.properties();
    properties.extend(image_defaults::config_schema_properties());
    properties.extend(walk_defaults::config_schema_properties(limits));
    properties.insert(
        "max_image_dimension".into(),
        json!({
            "type":"integer", "minimum":0, "maximum":u32::MAX,
            "description":"Max dimension for screenshot resizing (0 = no limit)."
        }),
    );
    let settings = Arc::new(Settings {
        config,
        sessions,
        limits,
        cursor: Box::new(cursor),
        enabled: Box::new(enabled),
    });
    for def in [
        ToolDef {
            name: "get_config".into(),
            description: "Return the current driver configuration.".into(),
            input_schema: json!({"type":"object","properties":{},"additionalProperties":false}),
            read_only: true, destructive: false, idempotent: true, open_world: false,
        },
        ToolDef {
            name: "set_config".into(),
            description: "Update driver configuration. Changes to max_image_dimension take effect immediately.\n\n\
                Pass each setting as its own field, e.g. `{\"max_image_dimension\": 0}`.\n\n\
                `cursor.badges` (`minimal` default, `verbose`, or `off`) sets when agent \
                cursors show their session name, for every cursor at once.\n\n\
                `get_window_state.max_elements` (1 to 5000) and `get_window_state.max_depth` \
                (1 or more), or `0` to clear, are saved defaults for `get_window_state` \
                reads that omit the argument and pass no `query` or `full_output`. A per-call \
                argument always wins. They apply to every session at once.".into(),
            input_schema: json!({"type":"object","properties":properties,"additionalProperties":false}),
            read_only: false, destructive: false, idempotent: true, open_world: false,
        },
    ] {
        registry.describe(def);
    }
    registry.settings = Some(settings);
}
impl Settings {
    pub(crate) fn invoke(&self, args: &Value, read_only: bool, id: Option<&str>) -> ToolResult {
        let session = self.sessions.as_deref().zip(id);
        let message = if read_only {
            "Driver configuration".to_owned()
        } else {
            match self.update(args, session) {
                Ok(message) => message,
                Err(error) => return ToolResult::error(error),
            }
        };
        let dimension = {
            let cfg = self.config.read().unwrap();
            session.map_or(cfg.max_image_dimension, |(sessions, id)| {
                sessions.effective_max_image_dimension(Some(id), &cfg)
            })
        };
        let mut payload = json!({
            "version": env!("CARGO_PKG_VERSION"),
            "platform": std::env::consts::OS,
            "max_image_dimension": dimension,
            "image": image_defaults::config_json(),
            "get_window_state": walk_defaults::config_json(self.limits),
        });
        if read_only {
            payload["schema_version"] = json!(1);
            payload["source_sha"] = json!(option_env!("CUA_DRIVER_SOURCE_SHA"));
            payload["agent_cursor"] = json!({"enabled": (self.enabled)(args)});
            payload["cursor"] = self.cursor.saved();
        }
        ToolResult::text(message).with_structured(payload)
    }

    fn update(
        &self,
        args: &Value,
        session: Option<(&SessionConfigRegistry, &str)>,
    ) -> Result<String, String> {
        let dimension = requested_dimension(args)?;
        walk_defaults::check_config_args(args, self.limits)?;
        image_defaults::check_config_args(args)?;
        let mut saved = Vec::new();
        let mut immediate = Vec::new();
        self.cursor.apply(args, &mut saved, &mut immediate)?;
        saved.extend(image_defaults::apply_config_args(args)?);
        immediate.extend(walk_defaults::apply_config_args(args, self.limits)?);
        let mut parts = Vec::new();
        if !saved.is_empty() {
            parts.push(format!("{} (applies to new sessions)", saved.join(", ")));
        }
        if !immediate.is_empty() {
            parts.push(format!("{} (applies now)", immediate.join(", ")));
        }
        if let Some(requested) = dimension {
            let shown = requested.map_or("default".to_owned(), |dim| dim.to_string());
            if let Some((sessions, id)) = session {
                match requested {
                    Some(dim) => sessions.set(id, dim),
                    None => sessions.clear(id),
                }
                parts.push(format!(
                    "{DIMENSION_KEY}={shown} (session-scoped; persisted default unchanged)"
                ));
            } else {
                {
                    let mut config = self.config.write().unwrap();
                    config.max_image_dimension = requested.unwrap_or(config.default_dimension);
                }
                let saved = config_file::update(|config| {
                    match requested {
                        Some(dim) => config.insert(DIMENSION_KEY.into(), dim.into()),
                        None => config.remove(DIMENSION_KEY),
                    };
                });
                parts.push(match saved {
                    Ok(()) => format!("{DIMENSION_KEY}={shown}"),
                    Err(error) => {
                        tracing::warn!("set_config: failed to persist {DIMENSION_KEY}: {error}");
                        format!("{DIMENSION_KEY}={shown} (applies until restart; {error})")
                    }
                });
            }
        }
        Ok(if parts.is_empty() {
            "Config unchanged (no known parameters).".to_owned()
        } else {
            format!("Config updated: {}", parts.join(", "))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screenshot_overrides_are_isolated_and_cannot_outlive_the_session() {
        let registry = SessionConfigRegistry::default();
        let global = DriverConfig {
            max_image_dimension: 1366,
            default_dimension: 1366,
        };
        let dimension = |id| registry.effective_max_image_dimension(id, &global);
        let id = "config-override-test";
        registry.set(id, 0);
        assert_eq!(dimension(Some(id)), 0);
        assert_eq!(dimension(None), 1366);
        assert_eq!(dimension(Some("another-session")), 1366);
        crate::session::fire_session_end(id);
        registry.clear(id);
        registry.set(id, 800);
        assert_eq!(dimension(Some(id)), 1366);
    }

    struct NoCursor;
    impl CursorDefaults for NoCursor {
        fn properties(&self) -> Map<String, Value> {
            Map::new()
        }
        fn saved(&self) -> Value {
            Value::Null
        }
        fn apply(&self, _: &Value, _: &mut Vec<String>, _: &mut Vec<String>) -> Result<(), String> {
            Ok(())
        }
    }

    /// A session's cap is never saved, so this leaves the user's file alone.
    #[test]
    fn a_session_cap_is_refused_when_unreadable_and_cleared_by_default() {
        let settings = Settings {
            config: Arc::new(RwLock::new(DriverConfig {
                max_image_dimension: 900,
                default_dimension: 1366,
            })),
            sessions: Some(Arc::default()),
            limits: WalkLimits {
                max_elements: 2000,
                max_depth: None,
            },
            cursor: Box::new(NoCursor),
            enabled: Box::new(|_| false),
        };
        let set = |value: Value| {
            let args = json!({ DIMENSION_KEY: value });
            settings.invoke(&args, false, Some("config-session-cap-test"))
        };
        let cap = |result: &ToolResult| {
            result.structured_content.as_ref().unwrap()[DIMENSION_KEY].clone()
        };
        assert_eq!(cap(&set(json!(400))), 400);
        for value in [
            json!(-1),
            json!(1.5),
            json!(1u64 << 32),
            json!("x"),
            json!(null),
        ] {
            assert_eq!(set(value.clone()).is_error, Some(true), "{value}");
        }
        let read = settings.invoke(&json!({}), true, Some("config-session-cap-test"));
        assert_eq!(cap(&read), 400);
        // The user's saved cap, not the built-in one.
        assert_eq!(cap(&set(json!("default"))), 900);
    }
}
