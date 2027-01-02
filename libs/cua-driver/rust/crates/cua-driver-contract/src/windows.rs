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

/// Tri-state checked value reported for a checkable control.
///
/// Serializes on the wire as `true`, `false`, or `"mixed"`. Absent when a
/// control is not checkable or the platform does not report its state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum CheckedState {
    Checked,
    Unchecked,
    Mixed,
}

impl CheckedState {
    /// Boolean value when the control is definitely checked or unchecked, or
    /// `None` for [`Self::Mixed`].
    pub const fn as_bool(self) -> Option<bool> {
        match self {
            Self::Checked => Some(true),
            Self::Unchecked => Some(false),
            Self::Mixed => None,
        }
    }
}

impl Serialize for CheckedState {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Checked => serializer.serialize_bool(true),
            Self::Unchecked => serializer.serialize_bool(false),
            Self::Mixed => serializer.serialize_str("mixed"),
        }
    }
}

impl<'de> Deserialize<'de> for CheckedState {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct CheckedStateVisitor;

        impl serde::de::Visitor<'_> for CheckedStateVisitor {
            type Value = CheckedState;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("true, false, or \"mixed\"")
            }

            fn visit_bool<E: serde::de::Error>(self, value: bool) -> Result<Self::Value, E> {
                Ok(if value {
                    CheckedState::Checked
                } else {
                    CheckedState::Unchecked
                })
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                match value {
                    "mixed" => Ok(CheckedState::Mixed),
                    _ => Err(E::invalid_value(serde::de::Unexpected::Str(value), &self)),
                }
            }
        }

        deserializer.deserialize_any(CheckedStateVisitor)
    }
}

fn nullable_checked_state_schema(_: &mut SchemaGenerator) -> Schema {
    json_schema!({
        "anyOf": [
            {"type": "boolean"},
            {"enum": ["mixed"], "type": "string"},
            {"type": "null"}
        ]
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, uniffi::Record)]
#[serde(deny_unknown_fields)]
pub struct ListAppsInput {}

impl ToolInput for ListAppsInput {
    const TOOL_NAME: &'static str = "list_apps";
}

// Keep the original empty ListAppsInput constructible by existing SDK clients.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AppDiscoveryInput {
    /// Return only default_apps, skipping the process and window inventory. The apps and processes arrays will be empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "bool")]
    pub defaults_only: Option<bool>,
}

impl ToolInput for AppDiscoveryInput {
    const TOOL_NAME: &'static str = ListAppsInput::TOOL_NAME;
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

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq, uniffi::Enum)]
#[serde(rename_all = "snake_case")]
pub enum PreferredAppSource {
    OsDefault,
    Running,
    Installed,
}

/// An application identity, without command lines, file paths or window titles.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq, uniffi::Record)]
pub struct PreferredApp {
    pub name: String,
    pub identifier: String,
    pub source: PreferredAppSource,
}

/// Each category is omitted when no permitted candidate is known.
#[derive(
    Debug, Clone, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq, uniffi::Record,
)]
pub struct DefaultApps {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "PreferredApp")]
    pub browser: Option<PreferredApp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "PreferredApp")]
    pub mail: Option<PreferredApp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "PreferredApp")]
    pub editor: Option<PreferredApp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "PreferredApp")]
    pub pdf: Option<PreferredApp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "PreferredApp")]
    pub terminal: Option<PreferredApp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "PreferredApp")]
    pub music: Option<PreferredApp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "PreferredApp")]
    pub chat: Option<PreferredApp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "PreferredApp")]
    pub notes: Option<PreferredApp>,
}

/// The extended wire response. Older daemons can omit the summary and older
/// clients can still read the original ListAppsOutput projection.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AppDiscoveryOutput {
    #[serde(flatten)]
    pub inventory: ListAppsOutput,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "DefaultApps")]
    pub default_apps: Option<DefaultApps>,
}

impl ToolOutput for AppDiscoveryOutput {}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, uniffi::Record)]
pub struct WindowBounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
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
    /// app during capture. `"passive_popup"` marks a nonmodal popup such as
    /// autocomplete while another window keeps keyboard focus. Skip both
    /// when choosing an input window. Omitted for ordinary windows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[uniffi(default = None)]
    pub kind: Option<String>,
}

/// What a native window is to a caller. Each platform classifies its windows
/// once, where it reads them. Listing, event tracking and target selection
/// share the answer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum WindowKind {
    #[default]
    Normal,
    /// A dialog, alert or sheet that takes its owner's input.
    ModalOrSheet,
    /// A nonmodal popup such as autocomplete, while another window keeps
    /// keyboard focus.
    TransientPopup,
    /// The control macOS attaches to an app while something captures it.
    SharingIndicator,
    /// Decoration that no tool can read or focus. Never listed.
    BackdropIgnore,
}

impl WindowKind {
    /// [`WindowInfo::kind`]. Windows a caller may choose carry none.
    pub const fn tag(self) -> Option<&'static str> {
        match self {
            Self::SharingIndicator => Some("window_sharing_indicator"),
            Self::TransientPopup => Some("passive_popup"),
            Self::Normal | Self::ModalOrSheet | Self::BackdropIgnore => None,
        }
    }

    pub fn from_tag(tag: Option<&str>) -> Self {
        [Self::SharingIndicator, Self::TransientPopup]
            .into_iter()
            .find(|kind| kind.tag() == tag)
            .unwrap_or_default()
    }

    /// Whether a call that names no window may mean this one.
    pub const fn is_target(self) -> bool {
        matches!(self, Self::Normal | Self::ModalOrSheet)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, uniffi::Record)]
pub struct ListWindowsOutput {
    pub windows: Vec<WindowInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_space_id: Option<u64>,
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
    /// Checked state for checkable controls: `true`, `false`, or `"mixed"`
    /// (indeterminate). Currently reported on Linux from AT-SPI `CHECKABLE`
    /// together with `CHECKED` and `INDETERMINATE`; absent when unknown or not
    /// checkable, never `false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "nullable_checked_state_schema")]
    pub checked: Option<CheckedState>,
    /// Whether an expandable control is expanded. Currently reported on Linux
    /// from AT-SPI `EXPANDED` only when `EXPANDABLE`; absent when unknown or
    /// not expandable, never `false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expanded: Option<bool>,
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
    /// The accessibility description. It can repeat the label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The row's help text or tooltip.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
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

/// One change of a `since` read.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, uniffi::Record)]
pub struct TreeChange {
    /// `added`, `changed`, `removed`, or `reindexed` for a run of unchanged
    /// rows whose indices moved together.
    pub change: String,
    /// The row's index: of this read for `added` and `changed`, of the
    /// baseline for `removed` and for the first row of `reindexed`. Absent for
    /// a display-only row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub element_index: Option<u64>,
    /// `reindexed` only: the baseline index of the last row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_element_index: Option<u64>,
    /// `reindexed` only: the index of the first row in this read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_element_index: Option<u64>,
    /// The row as `tree_markdown` prints it, without indentation or its
    /// leading `- `. Absent for `reindexed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row: Option<String>,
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
    /// How rows in `tree_markdown`, `tree_diff` and `tree_changes` hold app
    /// text. 1: in double quotes, escaped as in a JSON string, one row to a
    /// line. Absent from drivers that did not escape it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree_escaping: Option<u32>,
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
    /// The same changes as structured rows. Empty for `no_change`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree_changes: Option<Vec<TreeChange>>,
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
}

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
    fn list_apps_summary_is_optional_and_keeps_the_inventory_projection() {
        let mut reply = json!({"apps":[], "processes":[]});
        assert_eq!(
            crate::validate_success_output("list_apps", reply.clone()),
            Ok(true)
        );
        let legacy: AppDiscoveryOutput = serde_json::from_value(reply.clone()).unwrap();
        assert!(legacy.default_apps.is_none());
        reply["default_apps"] = json!({
            "browser":{"name":"Custom Browser","identifier":"custom.browser","source":"os_default"}
        });
        let output: AppDiscoveryOutput = serde_json::from_value(reply.clone()).unwrap();
        assert_eq!(
            output.default_apps.unwrap().browser.unwrap().source,
            PreferredAppSource::OsDefault
        );
        let original: ListAppsOutput = serde_json::from_value(reply.clone()).unwrap();
        assert!(original.apps.is_empty());
        assert_eq!(
            crate::validate_success_output("list_apps", reply.clone()),
            Ok(true)
        );
        reply["default_apps"]["browser"]["source"] = json!("guess");
        assert!(crate::validate_success_output("list_apps", reply).is_err());
        assert_eq!(
            serde_json::to_value(DefaultApps::default()).unwrap(),
            json!({})
        );
    }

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
            json!({"pid":7,"z_index":6,"layer":0,"kind":"passive_popup"}),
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
    fn a_since_read_carries_its_changes_as_rows() {
        let reply = json!({
            "pid":7,"window_id":9,"tree_format":"markdown","tree_escaping":1,
            "since_status":"diff","tree_diff":"since s1: ...",
            "tree_changes":[
                {"change":"added","element_index":4,"row":"[4] button \"Save\""},
                {"change":"changed","row":"label = \"Two\\nlines\""},
                {"change":"reindexed","element_index":5,"last_element_index":6,"new_element_index":6}
            ],
            "observations":[{"role":"AXGroup","depth":1,"description":"Swipe left","help":"More"}]
        });
        let output: WindowStateOutput = serde_json::from_value(reply.clone()).unwrap();
        output.validate().unwrap();
        assert_eq!(output.tree_changes.as_ref().unwrap()[1].element_index, None);
        assert_eq!(serde_json::to_value(&output).unwrap(), reply);
        assert_eq!(
            crate::validate_success_output("get_window_state", reply),
            Ok(true)
        );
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
    fn checked_and_expanded_states_round_trip_and_reject_invalid_values() {
        for (raw, expected) in [
            (json!(true), Some(CheckedState::Checked)),
            (json!(false), Some(CheckedState::Unchecked)),
            (json!("mixed"), Some(CheckedState::Mixed)),
            (json!(null), None),
        ] {
            let element: WindowElement = serde_json::from_value(json!({
                "element_index": 0,
                "role": "check box",
                "depth": 1,
                "checked": raw,
            }))
            .unwrap();
            assert_eq!(element.checked, expected);
            assert_eq!(element.expanded, None);
            let encoded = serde_json::to_value(&element).unwrap();
            assert_eq!(encoded.get("checked"), expected.as_ref().map(|_| &raw));
            assert!(encoded.get("expanded").is_none());
        }

        assert_eq!(CheckedState::Checked.as_bool(), Some(true));
        assert_eq!(CheckedState::Unchecked.as_bool(), Some(false));
        assert_eq!(CheckedState::Mixed.as_bool(), None);

        let absent: WindowElement = serde_json::from_value(json!({
            "element_index": 1,
            "role": "tree item",
            "depth": 0,
            "expanded": true,
        }))
        .unwrap();
        assert_eq!(absent.checked, None);
        assert_eq!(absent.expanded, Some(true));

        for invalid in [
            json!("true"),
            json!("false"),
            json!("on"),
            json!(1),
            json!(""),
        ] {
            let res = serde_json::from_value::<WindowElement>(json!({
                "element_index": 0,
                "role": "check box",
                "depth": 1,
                "checked": invalid,
            }));
            assert!(res.is_err(), "expected {invalid} to be rejected");
        }

        let schema = WindowStateOutput::output_schema();
        let props = &schema["properties"]["elements"]["items"]["properties"];
        assert_eq!(
            props["checked"],
            json!({
                "anyOf": [
                    {"type": "boolean"},
                    {"enum": ["mixed"], "type": "string"},
                    {"type": "null"}
                ]
            })
        );
        assert_eq!(props["expanded"], json!({"type": ["boolean", "null"]}));
    }
}
