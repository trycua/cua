// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Screenshot preferences for packed MCP. A session snapshots the saved
//! settings once, with independent overrides for format and JPEG quality.

use crate::{
    config_file::{self, read_config_value},
    image_utils::{ScreenshotEncoding, DEFAULT_JPEG_QUALITY, MAX_JPEG_QUALITY},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase", try_from = "String")]
pub enum ImageFormat {
    Png,
    Jpeg,
}

impl TryFrom<String> for ImageFormat {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        match value.as_str() {
            "png" => Ok(Self::Png),
            "jpeg" => Ok(Self::Jpeg),
            _ => Err("expected png or jpeg"),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ImageDefaults {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<ImageFormat>,
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "quality")]
    pub quality: Option<u8>,
}

// Validate the daemon handshake as well as the CLI and saved settings.
fn quality<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<u8>, D::Error> {
    let value = u8::deserialize(input)?;
    if !(1..=MAX_JPEG_QUALITY).contains(&value) {
        return Err(serde::de::Error::custom(
            "expected JPEG quality from 1 to 95",
        ));
    }
    Ok(Some(value))
}

impl ImageDefaults {
    pub fn is_empty(&self) -> bool {
        self.format.is_none() && self.quality.is_none()
    }

    pub fn with_saved(self) -> Self {
        self.with_fallback(&read_config_value("image").unwrap_or_default())
    }

    fn with_fallback(self, saved: &Value) -> Self {
        Self {
            format: self
                .format
                .or_else(|| ImageFormat::deserialize(&saved["format"]).ok()),
            quality: self
                .quality
                .or_else(|| quality(&saved["quality"]).ok().flatten()),
        }
    }

    pub fn encoding(self, args: &Value) -> Result<ScreenshotEncoding, String> {
        let format = args.get("format").filter(|v| !v.is_null());
        let saved_format = json!(self.format);
        let format = format.unwrap_or(&saved_format);
        let saved_quality = json!(self.quality);
        let quality = args
            .get("quality")
            .filter(|v| !v.is_null())
            .or_else(|| (format == "jpeg").then_some(&saved_quality));
        ScreenshotEncoding::from_args("format", Some(format), "quality", quality)
    }
}

pub fn config_json() -> Value {
    let saved = ImageDefaults::default().with_saved();
    json!({
        "format": saved.format.unwrap_or(ImageFormat::Png),
        "quality": saved.quality.unwrap_or(DEFAULT_JPEG_QUALITY)
    })
}

pub fn config_schema_properties() -> Map<String, Value> {
    Map::from_iter([
        (
            "image.format".into(),
            json!({
                "type":"string","enum":["png","jpeg","default"],
                "description":"Screenshot format for new packed MCP sessions. Default png."
            }),
        ),
        (
            "image.quality".into(),
            json!({
                "type":"integer","minimum":1,"maximum":MAX_JPEG_QUALITY,
                "description":"JPEG quality for new packed MCP sessions. Default 85."
            }),
        ),
    ])
}

/// Validate both keys before any platform setting is written. As for the
/// other dotted config keys, "default" clears one saved value.
pub fn check_config_args(args: &Value) -> Result<(), String> {
    if let Some(value) = args.get("image.format").filter(|v| *v != "default") {
        ImageFormat::deserialize(value)
            .map_err(|_| "image.format must be png, jpeg or default".to_owned())?;
    }
    if let Some(value) = args.get("image.quality").filter(|v| *v != "default") {
        quality(value).map_err(|_| {
            format!("image.quality must be an integer from 1 to {MAX_JPEG_QUALITY} or default")
        })?;
    }
    Ok(())
}

pub fn apply_config_args(args: &Value) -> Result<Vec<String>, String> {
    const FIELDS: [(&str, &str); 2] = [("image.format", "format"), ("image.quality", "quality")];
    if !FIELDS.iter().any(|(key, _)| args.get(*key).is_some()) {
        return Ok(Vec::new());
    }
    check_config_args(args)?;
    let mut updates = Vec::new();
    config_file::update(|config| {
        let mut saved = match config.remove("image") {
            Some(Value::Object(saved)) => saved,
            _ => Map::new(),
        };
        for (key, field) in FIELDS {
            if let Some(value) = args.get(key) {
                if value == "default" {
                    saved.remove(field);
                } else {
                    saved.insert(field.into(), value.clone());
                }
                updates.push(format!("{key}={value}"));
            }
        }
        config.insert("image".into(), saved.into());
    })?;
    Ok(updates)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_overrides_and_invalid_saved_fields_are_independent() {
        use ScreenshotEncoding::{Jpeg, Png};
        let resolve = |session: Value, saved: Value, call: Value| {
            serde_json::from_value::<ImageDefaults>(session)
                .unwrap()
                .with_fallback(&saved)
                .encoding(&call)
                .unwrap()
        };
        let saved = json!({"format":"jpeg","quality":75});
        assert_eq!(
            resolve(json!({}), saved.clone(), json!({})),
            Jpeg { quality: 75 }
        );
        assert_eq!(
            resolve(json!({"format":"png"}), saved.clone(), json!({})),
            Png
        );
        assert_eq!(
            resolve(json!({"quality":60}), saved.clone(), json!({})),
            Jpeg { quality: 60 }
        );
        assert_eq!(
            resolve(json!({"format":"png"}), saved, json!({"format":"jpeg"})),
            Jpeg { quality: 75 }
        );
        assert_eq!(
            resolve(json!({}), json!({"format":"jpeg","quality":96}), json!({})),
            Jpeg {
                quality: DEFAULT_JPEG_QUALITY
            }
        );
        assert_eq!(
            resolve(json!({}), json!({"format":"gif","quality":75}), json!({})),
            Png
        );
    }
}
