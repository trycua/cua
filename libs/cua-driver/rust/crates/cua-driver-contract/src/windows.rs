// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Portable native application discovery and exact-window observations.

use crate::{ToolInput, ToolOutput};
use schemars::{json_schema, JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Serialize};

fn string_schema(g: &mut SchemaGenerator) -> Schema {
    String::json_schema(g)
}
fn bool_schema(g: &mut SchemaGenerator) -> Schema {
    bool::json_schema(g)
}
fn pid_schema(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"type":"integer", "minimum":1, "maximum":4294967295_u64})
}
fn positive_integer_schema(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"type":"integer", "minimum":1})
}
fn nonnegative_integer_schema(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"type":"integer", "minimum":0})
}

fn nullable_pid_schema(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"type":["integer","null"], "minimum":0, "maximum":4294967295_u64})
}

fn nullable_z_index_schema(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"type":["integer","null"]})
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, uniffi::Record)]
#[serde(deny_unknown_fields)]
pub struct ListAppsInput {}

impl ToolInput for ListAppsInput {
    const TOOL_NAME: &'static str = "list_apps";
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, uniffi::Record)]
#[serde(deny_unknown_fields)]
pub struct ListWindowsInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "pid_schema")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "bool_schema")]
    pub on_screen_only: Option<bool>,
}

impl ToolInput for ListWindowsInput {
    const TOOL_NAME: &'static str = "list_windows";

    fn validate(&self) -> Result<(), String> {
        if self.pid == Some(0) {
            return Err("window discovery requires a positive process ID".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, uniffi::Record)]
#[serde(deny_unknown_fields)]
pub struct GetWindowStateInput {
    #[schemars(schema_with = "pid_schema")]
    pub pid: u32,
    #[schemars(schema_with = "positive_integer_schema")]
    pub window_id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "string_schema")]
    pub session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "string_schema")]
    pub query: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "bool_schema")]
    pub include_accessibility_tree: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "bool_schema")]
    pub include_screenshot: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "string_schema")]
    pub screenshot_out_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "positive_integer_schema")]
    pub max_elements: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "positive_integer_schema")]
    pub max_depth: Option<u32>,
    /// Optional per-call long-edge ceiling. Zero requests native resolution;
    /// omit it to preserve the configured session or global behavior.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "nonnegative_integer_schema")]
    pub max_image_dimension: Option<u32>,
    /// Wall-clock budget for the accessibility walk in milliseconds
    /// (default 1000 on every platform). A walk that runs out returns a
    /// partial tree flagged `truncated` rather than failing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "timeout_ms_schema")]
    #[uniffi(default = None)]
    pub timeout_ms: Option<u32>,
    /// Tree representation to return: `markdown` (default), `elements`, or
    /// `both`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "tree_format_schema")]
    #[uniffi(default = None)]
    pub tree_format: Option<String>,
    /// Return only what changed since this earlier `snapshot_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "string_schema")]
    #[uniffi(default = None)]
    pub since: Option<String>,
    /// Include `_note` and the full `background_input` report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "bool_schema")]
    #[uniffi(default = None)]
    pub verbose: Option<bool>,
    /// Restore the previous full response (both representations, all
    /// metadata, platform walk limits).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "bool_schema")]
    #[uniffi(default = None)]
    pub full_output: Option<bool>,
}

fn tree_format_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({"type":"string", "enum":["markdown","elements","both"]})
}

/// Bounds of the accessibility-walk budget, shared with every live backend
/// schema (`cua_driver_core::tool_schema::timeout_ms_schema`).
pub const TIMEOUT_MS_MIN: u32 = 100;
pub const TIMEOUT_MS_MAX: u32 = 120_000;

fn timeout_ms_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "type": "integer",
        "minimum": TIMEOUT_MS_MIN,
        "maximum": TIMEOUT_MS_MAX
    })
}

impl ToolInput for GetWindowStateInput {
    const TOOL_NAME: &'static str = "get_window_state";
    fn validate(&self) -> Result<(), String> {
        if self.pid == 0 || self.window_id == 0 {
            return Err("window observation requires positive process and window IDs".into());
        }
        if [self.max_elements, self.max_depth].contains(&Some(0)) {
            return Err("window observation limits must be positive".into());
        }
        if self
            .timeout_ms
            .is_some_and(|ms| !(TIMEOUT_MS_MIN..=TIMEOUT_MS_MAX).contains(&ms))
        {
            return Err(format!(
                "timeout_ms must be between {TIMEOUT_MS_MIN} and {TIMEOUT_MS_MAX} milliseconds"
            ));
        }
        if self.include_accessibility_tree == Some(false) && self.include_screenshot == Some(false)
        {
            return Err("window observation requires accessibility or screenshot capture".into());
        }
        Ok(())
    }
}

fn required_nullable<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, uniffi::Record)]
pub struct AppInfo {
    pub pid: u32,
    pub name: String,
    pub running: bool,
    pub active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_used: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, uniffi::Record)]
pub struct ListAppsOutput {
    pub apps: Vec<AppInfo>,
}

impl ToolOutput for ListAppsOutput {}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, uniffi::Record)]
pub struct WindowBounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// The pixels returned by this observation. All names are open strings so
/// a newer capture provider can be read by an older client.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq, uniffi::Record)]
pub struct CaptureEvidence {
    /// `exact_window`, `verified_crop` or `display`.
    pub scope: String,
    pub provider: String,
    /// Opaque layout identity. Compare for equality only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[uniffi(default=None)]
    pub layout_revision: Option<String>,
    /// `excluded`, `may_be_included` or `unknown`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[uniffi(default=None)]
    pub agent_overlay: Option<String>,
}

impl CaptureEvidence {
    pub fn display(
        provider: &str,
        layout_revision: Option<String>,
        overlay: &crate::AgentOverlayCapture,
    ) -> Self {
        use crate::AgentOverlayCaptureStatus::*;
        let visibility = match overlay.status {
            Excluded | NotPresent => "excluded",
            NotExcluded => "may_be_included",
        };
        Self {
            scope: "display".into(),
            provider: provider.into(),
            layout_revision,
            agent_overlay: Some(visibility.into()),
        }
    }
    pub fn exact_window(provider: &str) -> Self {
        Self {
            scope: "exact_window".into(),
            provider: provider.into(),
            layout_revision: None,
            agent_overlay: Some("excluded".into()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq, uniffi::Record)]
pub struct InventoryStatus {
    pub provider: String,
    /// `complete` or `partial`. A failed provider returns a tool error.
    pub completeness: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[uniffi(default=None)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, uniffi::Record)]
pub struct WindowInfo {
    pub window_id: u64,
    #[serde(deserialize_with = "required_nullable")]
    #[schemars(required, schema_with = "nullable_pid_schema")]
    pub pid: Option<u32>,
    pub app_name: String,
    pub title: String,
    pub bounds: WindowBounds,
    pub is_on_screen: bool,
    #[serde(deserialize_with = "required_nullable")]
    #[schemars(required, schema_with = "nullable_z_index_schema")]
    /// Higher values are closer to the front. Null means stacking order is unavailable; callers must not infer an order from array position.
    pub z_index: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layer: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimized: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_space_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_current_space: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space_ids: Option<Vec<u64>>,
    /// What the window is when it is not an ordinary application window.
    /// `"window_sharing_indicator"` marks the indicator macOS attaches to an
    /// app while something captures it: it is listed so callers can see the
    /// capture, but it is not one of the app's windows. Omitted for ordinary
    /// windows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[uniffi(default = None)]
    pub kind: Option<String>,
    /// `exact` or `unavailable`. Only exact bounds are usable for targeting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[uniffi(default=None)]
    pub geometry_status: Option<String>,
}

/// [`WindowInfo::kind`] of the window-sharing indicator macOS attaches to a
/// captured app.
pub const WINDOW_KIND_SHARING_INDICATOR: &str = "window_sharing_indicator";

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, uniffi::Record)]
pub struct ListWindowsOutput {
    pub windows: Vec<WindowInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_space_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[uniffi(default=None)]
    pub inventory: Option<InventoryStatus>,
}

impl ToolOutput for ListWindowsOutput {
    fn output_schema() -> serde_json::Value {
        let mut schema = crate::outputs::output_schema_with_additional_properties::<Self>(true);
        // Stacking semantics are part of the existing live discovery contract.
        schema["properties"]["windows"]["items"]["properties"]["z_index"]["description"] =
            serde_json::json!("Higher values are closer to the front. Null means the provider cannot observe stacking order; callers must not infer an order from array position or treat null as zero.");
        schema
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, uniffi::Record)]
pub struct ElementFrame {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, uniffi::Record)]
pub struct WindowElement {
    pub element_index: u64,
    pub role: String,
    pub depth: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub element_token: Option<String>,
    /// The platform's stable control id: UIA `AutomationId` on Windows,
    /// `AXIdentifier` on macOS. Linux omits this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected: Option<bool>,
    /// Whether the element is a password field. Windows reports it from UIA
    /// `IsPassword`: `false` only on `Edit` controls, absent when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_password: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_web_content: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actions: Option<Vec<String>>,
    /// macOS only: application-defined actions, with a readable name and the
    /// exact action envelope accepted by `click`. Windows and Linux omit this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_actions: Option<Vec<ElementCustomAction>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_index: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame: Option<ElementFrame>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    /// macOS only, from `AXURL`: a link's navigation target, or a web
    /// area's document URL. Windows and Linux omit this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Window-local pixels of the delivered image, after any downscaling.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[uniffi(default=None)]
    pub screenshot_frame: Option<ElementFrame>,
}

/// A readable native row with no action handle: static text, a label, a
/// read-only value. It comes from the same walk as `elements`, carries no
/// `element_index` or `element_token`, and no action tool accepts it.
/// `parent_index` names the nearest addressable ancestor in `elements`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, uniffi::Record)]
pub struct WindowObservation {
    pub role: String,
    pub depth: u32,
    /// The platform's stable control id: UIA `AutomationId` on Windows,
    /// `AXIdentifier` on macOS. Linux omits this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame: Option<ElementFrame>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_index: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_web_content: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, uniffi::Record)]
pub struct ElementCustomAction {
    pub name: String,
    pub raw: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, uniffi::Record)]
pub struct SnapshotImage {
    pub mime_type: String,
    pub data_base64: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, uniffi::Record)]
pub struct WindowStateOutput {
    pub pid: u32,
    pub window_id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree_markdown: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elements: Option<Vec<WindowElement>>,
    /// Display-only rows of the same walk. Absent means the platform did not
    /// observe them, never that the window has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observations: Option<Vec<WindowObservation>>,
    /// True when `observations` stopped at its row cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observations_truncated: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub element_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_element_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub returned_element_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filtered_element_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elements_complete: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub degraded: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub degraded_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncation_reason: Option<String>,
    /// Plain-language line saying the tree was cut at `max_elements` and how
    /// to read more.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncation_hint: Option<String>,
    /// Which representation this response carries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree_format: Option<String>,
    /// The `since` snapshot_id the caller asked to diff against.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    /// `diff`, `no_change`, or the reason a full read was returned instead
    /// (`unknown_snapshot`, `other_window`, `view_changed`, `too_much_changed`,
    /// `diff_too_large`, `no_snapshot`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_status: Option<String>,
    /// Added/changed/removed rows against `since`, one per line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree_diff: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screenshot_width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screenshot_height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screenshot_scale: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screenshot_mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screenshot_file_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screenshot_frame_valid: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_bounds: Option<WindowBounds>,
    /// Image content belongs to the MCP envelope, never structuredContent.
    #[serde(skip)]
    #[schemars(skip)]
    pub images: Vec<SnapshotImage>,
    /// Opaque action binding for the delivered image. Absent for preview reads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[uniffi(default=None)]
    pub capture_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[uniffi(default=None)]
    pub capture_provenance: Option<CaptureEvidence>,
    /// Stable refusal code on platforms with structured errors. Older
    /// producers may return a free-form explanation in its place.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "screenshot_error"
    )]
    #[schemars(schema_with = "screenshot_error_schema")]
    #[uniffi(default=None)]
    pub screenshot_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[uniffi(default=None)]
    pub frame_suppressed_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[uniffi(default=None)]
    pub geometry_status: Option<String>,
}

// Windows sends text, Linux and macOS send an object with a code and
// recovery metadata. Keep both wire forms. Only the typed projection
// extracts the code, leaving the original MCP envelope untouched.
fn screenshot_error<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum WireError {
        Text(String),
        Detail { code: String },
    }
    Ok(
        Option::<WireError>::deserialize(d)?.map(|error| match error {
            WireError::Text(text) => text,
            WireError::Detail { code } => code,
        }),
    )
}

fn screenshot_error_schema(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"anyOf":[{"type":"string"},{"type":"object","required":["code"],"properties":{"code":{"type":"string"}},"additionalProperties":true},{"type":"null"}]})
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, uniffi::Record)]
#[serde(deny_unknown_fields)]
pub struct ZoomInput {
    #[schemars(schema_with = "positive_integer_schema")]
    pub window_id: u64,
    pub x1: f64,
    pub y1: f64,
    pub x2: f64,
    pub y2: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "pid_schema")]
    #[uniffi(default=None)]
    pub pid: Option<u32>,
}

impl ToolInput for ZoomInput {
    const TOOL_NAME: &'static str = "zoom";
    fn validate(&self) -> Result<(), String> {
        if self.window_id == 0
            || self.pid == Some(0)
            || ![self.x1, self.y1, self.x2, self.y2]
                .iter()
                .all(|v| v.is_finite())
            || self.x1 >= self.x2
            || self.y1 >= self.y2
        {
            return Err("zoom requires a positive window id and non-empty finite rectangle".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, uniffi::Record)]
pub struct ZoomOutput {
    pub width: u32,
    pub height: u32,
    pub format: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[uniffi(default=None)]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[uniffi(default=None)]
    pub capture_provenance: Option<CaptureEvidence>,
}
impl ToolOutput for ZoomOutput {}

impl ToolOutput for WindowStateOutput {
    fn validate(&self) -> Result<(), String> {
        match (self.screenshot_width, self.screenshot_height) {
            (None, None) => {}
            (Some(width), Some(height)) if width > 0 && height > 0 => {}
            _ => return Err("screenshot dimensions must be a positive width/height pair".into()),
        }
        if self
            .screenshot_scale
            .is_some_and(|scale| !scale.is_finite() || scale <= 0.0)
        {
            return Err("screenshot_scale must be finite and positive".into());
        }
        if let (Some(elements), Some(returned)) = (&self.elements, self.returned_element_count) {
            if elements.len() as u64 != returned {
                return Err("returned_element_count does not match elements".into());
            }
        }
        if let (Some(total), Some(returned)) =
            (self.total_element_count, self.returned_element_count)
        {
            if returned > total {
                return Err("returned_element_count exceeds total_element_count".into());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn native_app_success_shapes_allow_unavailable_metadata() {
        for metadata in [
            json!({"bundle_id":"org.example.App", "kind":"desktop", "launch_path":"/Applications/Example.app", "last_used":null}),
            json!({"bundle_id":null, "kind":"desktop", "launch_path":"C:\\Example.exe", "last_used":null}),
            json!({"bundle_id":null, "kind":null, "launch_path":null, "last_used":null}),
        ] {
            let mut app =
                json!({"pid":7,"name":"Example","running":true,"active":false,"windows":[]});
            app.as_object_mut()
                .unwrap()
                .extend(metadata.as_object().unwrap().clone());
            let output: ListAppsOutput = serde_json::from_value(json!({"apps":[app]})).unwrap();
            assert_eq!(output.apps[0].pid, 7);
        }
    }

    #[test]
    fn native_window_success_shapes_preserve_unknown_pid_and_order() {
        for metadata in [
            json!({"pid":7,"z_index":4,"layer":0,"space_ids":[1],"current_space_id":1,"on_current_space":true}),
            json!({"pid":7,"z_index":0,"layer":0,"minimized":false}),
            json!({"pid":null,"z_index":null,"x":-10,"y":0,"width":100,"height":80}),
            json!({"pid":7,"z_index":5,"layer":0,"kind":"window_sharing_indicator"}),
        ] {
            let mut window = json!({"window_id":9007199254740993_u64,"app_name":"Example","title":"Document","bounds":{"x":-10,"y":0,"width":100,"height":80},"is_on_screen":true});
            window
                .as_object_mut()
                .unwrap()
                .extend(metadata.as_object().unwrap().clone());
            let output: ListWindowsOutput =
                serde_json::from_value(json!({"windows":[window]})).unwrap();
            assert_eq!(output.windows[0].window_id, 9007199254740993);
        }
        let missing = json!({"windows":[{"window_id":1,"pid":null,"app_name":"Example","title":"Document","bounds":{"x":0,"y":0,"width":100,"height":80},"is_on_screen":true}]});
        assert!(serde_json::from_value::<ListWindowsOutput>(missing).is_err());
    }

    #[test]
    fn window_state_supports_capture_only_and_degraded_native_shapes() {
        let capture: WindowStateOutput = serde_json::from_value(json!({
            "pid":7,"window_id":9,"screenshot_width":100,"screenshot_height":80,
            "screenshot_mime_type":"image/png","screenshot_file_path":"/tmp/example.png",
            "window_bounds":{"x":0,"y":0,"width":100,"height":80},"screenshot_scale":1.0
        }))
        .unwrap();
        assert!(capture.elements.is_none());
        assert!(capture.images.is_empty());
        for value in [
            json!({"pid":7,"window_id":9,"element_count":0,"elements":[],"tree_markdown":"","elements_complete":false,"degraded":true,"degraded_reason":"ax_window_unresolved"}),
            json!({"pid":7,"window_id":9,"element_count":1,"elements":[{"element_index":0,"role":"button","depth":1,"element_token":"s1:0","label":"Apply","frame":{"x":10,"y":20,"w":30,"h":40},"enabled":true}],"elements_complete":false,"screenshot_error":"capture unavailable"}),
            json!({"pid":7,"window_id":9,"elements":[{"element_index":0,"role":"button","depth":1}],"degraded":true,"degraded_reason":"accessibility_window_identity_unproven"}),
        ] {
            let output: WindowStateOutput = serde_json::from_value(value).unwrap();
            assert!(output.elements.is_some());
            output.validate().unwrap();
        }
    }

    #[test]
    fn images_are_envelope_only_and_not_structured_schema_fields() {
        let mut output: WindowStateOutput =
            serde_json::from_value(json!({"pid":7,"window_id":9})).unwrap();
        output.images.push(SnapshotImage {
            mime_type: "image/png".into(),
            data_base64: "aGVsbG8=".into(),
        });
        assert!(serde_json::to_value(&output)
            .unwrap()
            .get("images")
            .is_none());
        assert!(WindowStateOutput::output_schema()["properties"]
            .get("images")
            .is_none());
        assert_eq!(
            GetWindowStateInput::input_schema()["properties"]["max_elements"]["minimum"],
            1
        );
        assert_eq!(
            GetWindowStateInput::input_schema()["properties"]["max_image_dimension"]["minimum"],
            0
        );
        let native_resolution: GetWindowStateInput = serde_json::from_value(json!({
            "pid": 7,
            "window_id": 9,
            "max_image_dimension": 0
        }))
        .unwrap();
        native_resolution.validate().unwrap();
        assert_eq!(ListAppsInput::input_schema()["properties"], json!({}));
    }

    #[test]
    fn invalid_window_observation_metadata_fails_validation() {
        for extra in [
            json!({"screenshot_width":100}),
            json!({"screenshot_width":0,"screenshot_height":80}),
            json!({"screenshot_scale":0}),
            json!({"elements":[],"returned_element_count":1}),
            json!({"total_element_count":1,"returned_element_count":2}),
        ] {
            let mut value = json!({"pid":7,"window_id":9});
            value
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let output: WindowStateOutput = serde_json::from_value(value).unwrap();
            assert!(output.validate().is_err());
        }
    }

    #[test]
    fn capture_evidence_is_optional_and_both_existing_error_forms_decode() {
        let old: WindowStateOutput =
            serde_json::from_value(json!({"pid":7,"window_id":9})).unwrap();
        assert!(old.capture_provenance.is_none() && old.screenshot_error.is_none());
        assert_eq!(
            serde_json::to_value(old).unwrap(),
            json!({"pid":7,"window_id":9})
        );
        for (error, code) in [
            (json!("offline"), "offline"),
            (
                json!({"code":"window_occluded","suggestion":"refresh"}),
                "window_occluded",
            ),
        ] {
            let partial: WindowStateOutput = serde_json::from_value(json!({"pid":7,"window_id":9,
                "screenshot_error":error,"frame_suppressed_reason":"ambiguous_accessible_root"}))
            .unwrap();
            assert_eq!(partial.screenshot_error.as_deref(), Some(code));
            assert_eq!(
                partial.frame_suppressed_reason.as_deref(),
                Some("ambiguous_accessible_root")
            );
        }
        let observed:WindowStateOutput=serde_json::from_value(json!({"pid":7,"window_id":9,
            "geometry_status":"unavailable","capture_id":"binding-1","capture_provenance":{"scope":"exact_window","provider":"future_provider"},
            "elements":[{"element_index":0,"role":"button","depth":0,"screenshot_frame":{"x":0,"y":3,"w":10,"h":20}}]})).unwrap();
        assert_eq!(observed.capture_id.as_deref(), Some("binding-1"));
        assert_eq!(
            observed.capture_provenance.unwrap().provider,
            "future_provider"
        );
        assert_eq!(
            observed.elements.unwrap()[0]
                .screenshot_frame
                .as_ref()
                .unwrap()
                .h,
            20.0
        );
    }

    #[test]
    fn inventory_and_layout_keep_wire_keys_and_preserve_extensions() {
        let inventory: ListWindowsOutput = serde_json::from_value(json!({"windows":[],
          "inventory":{"provider":"x11","completeness":"partial","reason":"xwayland_only"}}))
        .unwrap();
        assert_eq!(
            inventory.inventory.unwrap().reason.as_deref(),
            Some("xwayland_only")
        );
        let size:crate::ScreenSizeOutput=serde_json::from_value(json!({"width":900,"height":600,"scale_factor":1.0,
        "frame_origin":{"x":-200,"y":0},"monitors":[{"name":"DP","frame_x":null,"frame_y":null,"width":100,"height":100,"scale":1.0,"powered":false}],
        "future_property":42})).unwrap();
        assert_eq!(size.frame_origin.unwrap().x, -200);
        assert_eq!(size.monitors.unwrap()[0].frame_x, None);
        assert_eq!(size.extensions["future_property"], 42);
    }
}
