// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Optional window metadata and capture timestamp paired with a staged
//! single-window frame (`window_frame_info`, sent beside `window_frame_path`).
//!
//! A trusted caller that already captures the desktop may stage a single
//! window PNG and pass its geometry, pixel size, scale, and `CLOCK_UPTIME_RAW`
//! capture timestamp alongside a `get_window_state` request so the daemon can
//! reuse the frame without issuing another window capture against WindowServer.
//!
//! [`WindowFrameInfo::from_value`] accepts only a complete, well-formed
//! version 1 object and returns `None` for anything else (missing fields,
//! unsupported version, wrong types, non-finite or non-positive dimensions or
//! scale, or a scale that disagrees with `pixel_* / width|height`). `None`
//! causes the daemon to skip the staged window frame and fall through cleanly.

use serde_json::{Map, Value};

/// The only `window_frame_info.version` this daemon understands.
pub const WINDOW_FRAME_INFO_VERSION: u32 = 1;

/// Largest difference allowed between `scale` and `pixel_* / width|height`.
const SCALE_TOLERANCE: f64 = 0.01;

/// The captured window identity and bounds, in global top-left points.
#[derive(Clone, Debug, PartialEq)]
pub struct CapturedWindow {
    pub window_id: u32,
    pub pid: i32,
    pub layer: i32,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Validated `window_frame_info` version 1.
#[derive(Clone, Debug, PartialEq)]
pub struct WindowFrameInfo {
    pub version: u32,
    pub window: CapturedWindow,
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub scale: f64,
    /// Capture timestamp in nanoseconds on `CLOCK_UPTIME_RAW`.
    pub captured_uptime_ns: u64,
}

impl WindowFrameInfo {
    /// Parse and validate a wire `window_frame_info` value. Returns `None` for
    /// anything this daemon cannot use as-is; callers then skip the staged
    /// window frame and fall back cleanly.
    pub fn from_value(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        if object.get("version")?.as_u64()? != u64::from(WINDOW_FRAME_INFO_VERSION) {
            return None;
        }
        let window = parse_window(object.get("window")?.as_object()?)?;
        let pixel_width = u32_field(object, "pixel_width")?;
        let pixel_height = u32_field(object, "pixel_height")?;
        let scale = positive_field(object, "scale")?;
        let captured_uptime_ns = object.get("captured_uptime_ns")?.as_u64()?;
        if pixel_width == 0 || pixel_height == 0 {
            return None;
        }
        let matches = |pixels: u32, points: f64| {
            (f64::from(pixels) / points - scale).abs() <= SCALE_TOLERANCE
        };
        if !matches(pixel_width, window.width) || !matches(pixel_height, window.height) {
            return None;
        }
        Some(Self {
            version: WINDOW_FRAME_INFO_VERSION,
            window,
            pixel_width,
            pixel_height,
            scale,
            captured_uptime_ns,
        })
    }
}

fn parse_window(object: &Map<String, Value>) -> Option<CapturedWindow> {
    Some(CapturedWindow {
        window_id: u32_field(object, "window_id")?,
        pid: i32_field(object, "pid")?,
        layer: i32_field(object, "layer")?,
        x: finite_field(object, "x")?,
        y: finite_field(object, "y")?,
        width: positive_field(object, "width")?,
        height: positive_field(object, "height")?,
    })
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
            "window": {
                "window_id": 42,
                "pid": 1234,
                "layer": 0,
                "x": -100.0,
                "y": 50.0,
                "width": 800.0,
                "height": 600.0
            },
            "pixel_width": 1600,
            "pixel_height": 1200,
            "scale": 2.0,
            "captured_uptime_ns": 12_345_678_900u64
        })
    }

    fn with(mut value: Value, edit: impl FnOnce(&mut Value)) -> Value {
        edit(&mut value);
        value
    }

    #[test]
    fn parses_a_complete_version_1_object_and_ignores_extra_keys() {
        let info = WindowFrameInfo::from_value(&valid()).expect("valid info");
        assert_eq!(
            info,
            WindowFrameInfo {
                version: WINDOW_FRAME_INFO_VERSION,
                window: CapturedWindow {
                    window_id: 42,
                    pid: 1234,
                    layer: 0,
                    x: -100.0,
                    y: 50.0,
                    width: 800.0,
                    height: 600.0,
                },
                pixel_width: 1600,
                pixel_height: 1200,
                scale: 2.0,
                captured_uptime_ns: 12_345_678_900,
            }
        );

        let extra = with(valid(), |v| v["future_field"] = json!({"a": 1}));
        assert_eq!(WindowFrameInfo::from_value(&extra), Some(info));

        let floating = with(valid(), |v| {
            v["window"]["layer"] = json!(20);
            v["captured_uptime_ns"] = json!(u64::MAX);
        });
        let floating = WindowFrameInfo::from_value(&floating).expect("positive layer allowed");
        assert_eq!(floating.window.layer, 20);
        assert_eq!(floating.captured_uptime_ns, u64::MAX);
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
            assert_eq!(WindowFrameInfo::from_value(&value), None, "{version}");
        }
        let missing = with(valid(), |v| {
            v.as_object_mut().unwrap().remove("version");
        });
        assert_eq!(WindowFrameInfo::from_value(&missing), None);
        for not_object in [json!(null), json!([]), json!("info"), json!(1), json!(true)] {
            assert_eq!(WindowFrameInfo::from_value(&not_object), None);
        }
    }

    #[test]
    fn rejects_malformed_window_and_frame_fields() {
        let bad_top: [(&str, Value); 14] = [
            ("window", json!("none")),
            ("window", Value::Null),
            ("pixel_width", json!(0)),
            ("pixel_width", json!(-1600)),
            ("pixel_width", json!(1600.5)),
            ("pixel_width", json!(1640)),
            ("pixel_width", json!(u64::from(u32::MAX) + 1)),
            ("pixel_height", json!(0)),
            ("pixel_height", json!("1200")),
            ("scale", json!(0.0)),
            ("scale", json!(-2.0)),
            ("scale", json!(1.0)),
            ("captured_uptime_ns", json!(-1)),
            ("captured_uptime_ns", json!(12.5)),
        ];
        for (key, value) in bad_top {
            let info = with(valid(), |v| v[key] = value.clone());
            assert_eq!(WindowFrameInfo::from_value(&info), None, "{key}={value}");
        }

        let bad_window: [(&str, Value); 13] = [
            ("window_id", json!(-1)),
            ("window_id", json!("42")),
            ("window_id", json!(u64::from(u32::MAX) + 1)),
            ("pid", json!(1u64 << 40)),
            ("pid", json!("1234")),
            ("layer", json!("0")),
            ("layer", json!(0.5)),
            ("x", json!("0")),
            ("y", Value::Null),
            ("width", json!(0.0)),
            ("width", json!(-800.0)),
            ("height", json!(0.0)),
            ("height", json!(-600.0)),
        ];
        for (key, value) in bad_window {
            let info = with(valid(), |v| v["window"][key] = value.clone());
            assert_eq!(
                WindowFrameInfo::from_value(&info),
                None,
                "window.{key}={value}"
            );
        }

        let huge: Value = serde_json::from_str(
            r#"{"version":1,"window":{"window_id":1,"pid":2,"layer":0,"x":0,"y":0,"width":1e999,"height":600},"pixel_width":1600,"pixel_height":1200,"scale":2,"captured_uptime_ns":1}"#,
        )
        .unwrap_or(Value::Null);
        assert_eq!(WindowFrameInfo::from_value(&huge), None);

        let huge_uptime: Value = serde_json::from_str(
            r#"{"version":1,"window":{"window_id":1,"pid":2,"layer":0,"x":0,"y":0,"width":800,"height":600},"pixel_width":1600,"pixel_height":1200,"scale":2,"captured_uptime_ns":18446744073709551616}"#,
        )
        .unwrap_or(Value::Null);
        assert_eq!(WindowFrameInfo::from_value(&huge_uptime), None);

        for key in [
            "window",
            "pixel_width",
            "pixel_height",
            "scale",
            "captured_uptime_ns",
        ] {
            let missing = with(valid(), |v| {
                v.as_object_mut().unwrap().remove(key);
            });
            assert_eq!(WindowFrameInfo::from_value(&missing), None, "{key}");
        }
        for key in ["window_id", "pid", "layer", "x", "y", "width", "height"] {
            let missing = with(valid(), |v| {
                v["window"].as_object_mut().unwrap().remove(key);
            });
            assert_eq!(WindowFrameInfo::from_value(&missing), None, "window.{key}");
        }
    }
}
