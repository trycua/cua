// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Shared runtime settings. The overlay supplies its own saved preferences
//! so the driver core has no dependency on the renderer.

use crate::{
    config_file, fast_path, image_defaults,
    protocol::ToolResult,
    tool::{ToolDef, ToolRegistry},
    tool_args::ArgsExt,
    walk_defaults::{self, WalkLimits},
};
use serde_json::{json, Map, Value};
use std::{
    collections::HashMap,
    sync::{Arc, RwLock},
};

#[derive(Clone)]
pub struct DriverConfig {
    /// Long edge cap in pixels. Zero leaves the image at native size.
    pub max_image_dimension: u32,
}

impl DriverConfig {
    pub fn load(limits: WalkLimits, default_dimension: u32) -> Self {
        walk_defaults::load_active(limits);
        let max_image_dimension = config_file::read_config_value("max_image_dimension")
            .and_then(|v| v.as_u64())
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(default_dimension);
        Self {
            max_image_dimension,
        }
    }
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

struct Settings {
    config: Arc<RwLock<DriverConfig>>,
    sessions: Option<Arc<SessionConfigRegistry>>,
    limits: WalkLimits,
    cursor: Box<dyn CursorDefaults>,
    enabled: Box<dyn Fn(&Value) -> bool + Send + Sync>,
}

pub fn register(
    registry: &mut ToolRegistry,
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
    properties.insert("fast_path".into(), fast_path::wire::config_schema());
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
                `cursor.motion.style`, `cursor.motion.timing` and `cursor.motion.effects.<name>` \
                (`on`, `off`, or `default`) save the default cursor motion for sessions started afterwards. \
                `cursor.motion: \"default\"` clears every saved cursor motion default.\n\n\
                `cursor.badges` (`minimal` default, `verbose`, or `off`) sets the agent cursor badge \
                for every cursor at once.\n\n\
                `cursor.float` (float at rest and while moving) and `cursor.halo` (soft glow) are \
                `on` (default), `off` or `default`; `cursor.rotate` is `heading` (default), `lean`, \
                `off` or `default`. All apply to every cursor at once.\n\n\
                `get_window_state.max_elements` (1 to 5000) and `get_window_state.max_depth` \
                (1 or more), or `0` to clear, are saved defaults for `get_window_state` \
                reads that omit the argument and pass no `query` or `full_output`. A per-call \
                argument always wins. They apply to every session at once.".into(),
            input_schema: json!({"type":"object","properties":properties,"additionalProperties":false}),
            read_only: false, destructive: false, idempotent: true, open_world: false,
        },
    ] {
        let settings = settings.clone();
        let read_only = def.read_only;
        registry.register_handler(def, move |args| std::future::ready(settings.invoke(&args, read_only)));
    }
}

impl Settings {
    fn invoke(&self, args: &Value, read_only: bool) -> ToolResult {
        let session = self
            .sessions
            .as_deref()
            .zip(args.get("_session_id").and_then(Value::as_str));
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
            "fast_path": fast_path::wire::config_value(),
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
        let dimension = args
            .opt_u64("max_image_dimension")
            .map(|dim| {
                u32::try_from(dim)
                    .map_err(|_| format!("max_image_dimension {dim} exceeds u32::MAX"))
            })
            .transpose()?;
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
        if let Some(mode) = fast_path::wire::apply_config_args(args)? {
            parts.push(format!(
                "fast_path={} (applies now, not saved)",
                mode.as_str()
            ));
        }
        if let Some(dim) = dimension {
            if let Some((sessions, id)) = session {
                sessions.set(id, dim);
                parts.push(format!(
                    "max_image_dimension={dim} (session-scoped; persisted default unchanged)"
                ));
            } else {
                let mut cfg = self.config.write().unwrap();
                cfg.max_image_dimension = dim;
                if let Err(e) = config_file::write_config_key("max_image_dimension", dim.into()) {
                    tracing::warn!("set_config: failed to persist max_image_dimension: {e}");
                }
                parts.push(format!("max_image_dimension={dim}"));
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
}
