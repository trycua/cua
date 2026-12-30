// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Optional display and window metadata captured together with a staged
//! display frame (`display_frame_info`, sent beside `display_frame_path`).
//!
//! A caller that already captured the main display usually also knows the
//! display geometry and the on-screen window list at the moment of capture.
//! Passing them along lets `get_window_state` crop from the staged frame
//! without asking a busy WindowServer for the same facts again.
//!
//! The metadata is advisory: [`DisplayFrameInfo::from_value`] accepts only a
//! complete, well-formed version 1 object and returns `None` for anything
//! else (missing, unsupported version, wrong types, non-finite or
//! non-positive geometry, too many windows, duplicate ids). `None` means the
//! daemon uses its own live queries exactly as before.

use serde_json::{Map, Value};
use std::collections::HashSet;

/// The only `display_frame_info.version` this daemon understands.
pub const DISPLAY_FRAME_INFO_VERSION: u32 = 1;

/// Most windows a caller may list. Longer lists are refused as a whole.
pub const MAX_DISPLAY_FRAME_WINDOWS: usize = 64;

/// Largest difference allowed between `scale` and `pixel_* / width|height`.
const SCALE_TOLERANCE: f64 = 0.01;

/// The captured display, in global top-left points plus its pixel size.
#[derive(Clone, Debug, PartialEq)]
pub struct FrameDisplay {
    pub id: u32,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub scale: f64,
}

/// One on-screen window at capture time, in global top-left points.
#[derive(Clone, Debug, PartialEq)]
pub struct FrameWindow {
    pub window_id: u32,
    pub pid: i32,
    pub layer: i32,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    /// `None` when the caller did not know the window's alpha.
    pub alpha: Option<f64>,
}

/// Validated `display_frame_info` version 1.
#[derive(Clone, Debug, PartialEq)]
pub struct DisplayFrameInfo {
    pub display: FrameDisplay,
    /// On-screen windows, front to back. `None` when the caller sent none.
    pub windows: Option<Vec<FrameWindow>>,
    /// The caller stopped listing windows before reaching the back of the
    /// stack, so only windows in front of a listed one are known.
    pub windows_truncated: bool,
}

impl DisplayFrameInfo {
    /// Parse and validate a wire `display_frame_info` value. Returns `None`
    /// for anything this daemon cannot use as-is; callers then fall back to
    /// live queries.
    pub fn from_value(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        if object.get("version")?.as_u64()? != u64::from(DISPLAY_FRAME_INFO_VERSION) {
            return None;
        }
        let display = parse_display(object.get("display")?.as_object()?)?;
        let windows = match object.get("windows") {
            None | Some(Value::Null) => None,
            Some(Value::Array(entries)) => Some(parse_windows(entries)?),
            Some(_) => return None,
        };
        let windows_truncated = match object.get("windows_truncated") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(truncated)) => *truncated,
            Some(_) => return None,
        };
        Some(Self {
            display,
            windows,
            windows_truncated,
        })
    }
}

fn parse_display(object: &Map<String, Value>) -> Option<FrameDisplay> {
    let display = FrameDisplay {
        id: u32_field(object, "id")?,
        x: finite_field(object, "x")?,
        y: finite_field(object, "y")?,
        width: positive_field(object, "width")?,
        height: positive_field(object, "height")?,
        pixel_width: u32_field(object, "pixel_width")?,
        pixel_height: u32_field(object, "pixel_height")?,
        scale: positive_field(object, "scale")?,
    };
    if display.pixel_width == 0 || display.pixel_height == 0 {
        return None;
    }
    let matches = |pixels: u32, points: f64| {
        (f64::from(pixels) / points - display.scale).abs() <= SCALE_TOLERANCE
    };
    (matches(display.pixel_width, display.width) && matches(display.pixel_height, display.height))
        .then_some(display)
}

fn parse_windows(entries: &[Value]) -> Option<Vec<FrameWindow>> {
    if entries.len() > MAX_DISPLAY_FRAME_WINDOWS {
        return None;
    }
    let mut seen = HashSet::with_capacity(entries.len());
    entries
        .iter()
        .map(|entry| {
            let window = parse_window(entry.as_object()?)?;
            seen.insert(window.window_id).then_some(window)
        })
        .collect()
}

fn parse_window(object: &Map<String, Value>) -> Option<FrameWindow> {
    let alpha = match object.get("alpha") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_f64()
                .filter(|alpha| alpha.is_finite() && (0.0..=1.0).contains(alpha))?,
        ),
    };
    let window = FrameWindow {
        window_id: u32_field(object, "window_id")?,
        pid: i32_field(object, "pid")?,
        layer: i32_field(object, "layer")?,
        x: finite_field(object, "x")?,
        y: finite_field(object, "y")?,
        width: finite_field(object, "width")?,
        height: finite_field(object, "height")?,
        alpha,
    };
    (window.width >= 0.0 && window.height >= 0.0).then_some(window)
}

fn finite_field(object: &Map<String, Value>, key: &str) -> Option<f64> {
    object.get(key)?.as_f64().filter(|value| value.is_finite())
}

fn positive_field(object: &Map<String, Value>, key: &str) -> Option<f64> {
    finite_field(object, key).filter(|value| *value > 0.0)
}

fn u32_field(object: &Map<String, Value>, key: &str) -> Option<u32> {
    u32::try_from(object.get(key)?.as_u64()?).ok()
}

fn i32_field(object: &Map<String, Value>, key: &str) -> Option<i32> {
    i32::try_from(object.get(key)?.as_i64()?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn valid() -> Value {
        json!({
            "version": 1,
            "display": {
                "id": 1,
                "x": 0.0,
                "y": 0.0,
                "width": 1280.0,
                "height": 800.0,
                "pixel_width": 2560,
                "pixel_height": 1600,
                "scale": 2.0
            },
            "windows": [
                {
                    "window_id": 42,
                    "pid": 1234,
                    "layer": 0,
                    "x": 100.0,
                    "y": 50.0,
                    "width": 800.0,
                    "height": 600.0,
                    "alpha": 1.0
                },
                {
                    "window_id": 7,
                    "pid": 99,
                    "layer": 20,
                    "x": 0.0,
                    "y": 0.0,
                    "width": 1280.0,
                    "height": 800.0
                }
            ],
            "windows_truncated": false
        })
    }

    fn with(mut value: Value, edit: impl FnOnce(&mut Value)) -> Value {
        edit(&mut value);
        value
    }

    #[test]
    fn parses_a_complete_version_1_object() {
        let info = DisplayFrameInfo::from_value(&valid()).expect("valid info");
        assert_eq!(
            info.display,
            FrameDisplay {
                id: 1,
                x: 0.0,
                y: 0.0,
                width: 1280.0,
                height: 800.0,
                pixel_width: 2560,
                pixel_height: 1600,
                scale: 2.0,
            }
        );
        let windows = info.windows.expect("windows listed");
        assert_eq!(windows.len(), 2);
        assert_eq!(
            windows[0],
            FrameWindow {
                window_id: 42,
                pid: 1234,
                layer: 0,
                x: 100.0,
                y: 50.0,
                width: 800.0,
                height: 600.0,
                alpha: Some(1.0),
            }
        );
        assert_eq!(windows[1].alpha, None, "alpha is optional");
        assert!(!info.windows_truncated);
    }

    #[test]
    fn windows_and_truncation_flag_are_optional() {
        let bare = with(valid(), |v| {
            let object = v.as_object_mut().unwrap();
            object.remove("windows");
            object.remove("windows_truncated");
        });
        let info = DisplayFrameInfo::from_value(&bare).expect("display alone is enough");
        assert_eq!(info.windows, None);
        assert!(!info.windows_truncated);

        let truncated = with(valid(), |v| v["windows_truncated"] = json!(true));
        assert!(
            DisplayFrameInfo::from_value(&truncated)
                .unwrap()
                .windows_truncated
        );

        let null_windows = with(valid(), |v| v["windows"] = Value::Null);
        assert_eq!(
            DisplayFrameInfo::from_value(&null_windows).unwrap().windows,
            None
        );

        let extra = with(valid(), |v| v["future_field"] = json!({"a": 1}));
        assert!(
            DisplayFrameInfo::from_value(&extra).is_some(),
            "unknown keys are ignored"
        );
    }

    #[test]
    fn rejects_missing_or_unsupported_versions() {
        for version in [
            json!(0),
            json!(2),
            json!(-1),
            json!(1.5),
            json!("1"),
            Value::Null,
        ] {
            let value = with(valid(), |v| v["version"] = version.clone());
            assert_eq!(DisplayFrameInfo::from_value(&value), None, "{version}");
        }
        let missing = with(valid(), |v| {
            v.as_object_mut().unwrap().remove("version");
        });
        assert_eq!(DisplayFrameInfo::from_value(&missing), None);
        for not_object in [json!(null), json!([]), json!("info"), json!(1)] {
            assert_eq!(DisplayFrameInfo::from_value(&not_object), None);
        }
    }

    #[test]
    fn rejects_malformed_display_geometry() {
        let bad: [(&str, Value); 14] = [
            ("width", json!(0.0)),
            ("width", json!(-1280.0)),
            ("height", json!(0.0)),
            ("height", json!(-800.0)),
            ("scale", json!(0.0)),
            ("scale", json!(-2.0)),
            ("scale", json!(1.0)),
            ("pixel_width", json!(0)),
            ("pixel_width", json!(2561.5)),
            ("pixel_width", json!(2600)),
            ("pixel_height", json!(-1600)),
            ("id", json!(-1)),
            ("x", json!("0")),
            ("y", Value::Null),
        ];
        for (key, value) in bad {
            let info = with(valid(), |v| v["display"][key] = value.clone());
            assert_eq!(DisplayFrameInfo::from_value(&info), None, "{key}={value}");
        }
        // serde_json cannot carry NaN or infinity as numbers; they arrive as
        // `null` (or a string), which is refused above. Values that overflow
        // f64 parse as infinite and are refused too.
        let huge: Value = serde_json::from_str(
            r#"{"version":1,"display":{"id":1,"x":0,"y":0,"width":1e999,"height":800,"pixel_width":2560,"pixel_height":1600,"scale":2}}"#,
        )
        .unwrap_or(Value::Null);
        assert_eq!(DisplayFrameInfo::from_value(&huge), None);
        for key in [
            "id",
            "x",
            "y",
            "width",
            "height",
            "pixel_width",
            "pixel_height",
            "scale",
        ] {
            let missing = with(valid(), |v| {
                v["display"].as_object_mut().unwrap().remove(key);
            });
            assert_eq!(DisplayFrameInfo::from_value(&missing), None, "{key}");
        }
        let missing_display = with(valid(), |v| {
            v.as_object_mut().unwrap().remove("display");
        });
        assert_eq!(DisplayFrameInfo::from_value(&missing_display), None);
    }

    #[test]
    fn rejects_malformed_window_lists() {
        let cases: [Value; 10] = [
            with(valid(), |v| v["windows"] = json!("none")),
            with(valid(), |v| v["windows"][0]["window_id"] = json!(-1)),
            with(valid(), |v| v["windows"][0]["pid"] = json!(1u64 << 40)),
            with(valid(), |v| v["windows"][0]["layer"] = json!("0")),
            with(valid(), |v| v["windows"][0]["width"] = json!(-1.0)),
            with(valid(), |v| v["windows"][0]["alpha"] = json!(1.5)),
            with(valid(), |v| v["windows"][0]["alpha"] = json!(-0.1)),
            with(valid(), |v| v["windows"][1]["window_id"] = json!(42)),
            with(valid(), |v| v["windows"][1] = json!(7)),
            with(valid(), |v| v["windows_truncated"] = json!("yes")),
        ];
        for case in cases {
            assert_eq!(DisplayFrameInfo::from_value(&case), None, "{case}");
        }

        let window = valid()["windows"][0].clone();
        let at_limit = (0..MAX_DISPLAY_FRAME_WINDOWS as u32)
            .map(|id| with(window.clone(), |w| w["window_id"] = json!(id + 1)))
            .collect::<Vec<_>>();
        let full = with(valid(), |v| v["windows"] = json!(at_limit));
        assert_eq!(
            DisplayFrameInfo::from_value(&full)
                .unwrap()
                .windows
                .unwrap()
                .len(),
            MAX_DISPLAY_FRAME_WINDOWS
        );
        let mut over = at_limit.clone();
        over.push(with(window, |w| w["window_id"] = json!(9999)));
        let over = with(valid(), |v| v["windows"] = json!(over));
        assert_eq!(DisplayFrameInfo::from_value(&over), None);
    }
}
