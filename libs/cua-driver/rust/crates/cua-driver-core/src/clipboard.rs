// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Cross-platform clipboard tools and platform backend seam.

use std::sync::Arc;

use cua_driver_contract::{
    ClipboardReadInput, ClipboardReadOutput, ClipboardWriteInput, ClipboardWriteOutput,
};

use crate::protocol::ToolResult;

pub trait ClipboardBackend: Send + Sync {
    fn available_formats(&self) -> Result<Vec<String>, String>;
    fn read_text(&self) -> Result<Option<String>, String>;
    fn write_text(&self, text: String) -> Result<(), String>;
    fn write_image(&self, absolute_path: &str) -> Result<(), String>;
    fn write_file_url(&self, absolute_path: &str) -> Result<(), String>;
}

fn normalize_types(mut types: Vec<String>) -> Vec<String> {
    types.sort();
    types.dedup();
    types
}

fn unavailable(operation: &str, error: impl Into<String>) -> ToolResult {
    let message = error.into();
    ToolResult::error(format!("Clipboard {operation} is unavailable: {message}")).with_structured(
        serde_json::json!({
            "supported": false,
            "capability": format!("clipboard.{operation}"),
            "status": "unavailable",
            "error_code": "clipboard_unavailable",
            "privacy_sensitive": true,
            "content_redacted_from_telemetry": true,
        }),
    )
}

pub(crate) async fn read(
    backend: Arc<dyn ClipboardBackend>,
    input: ClipboardReadInput,
) -> ToolResult {
    let result = tokio::task::spawn_blocking(move || {
        let types = normalize_types(backend.available_formats()?);
        let text = if input.include_text {
            backend.read_text()?
        } else {
            None
        };
        Ok::<_, String>((types, text))
    })
    .await;

    let (types, text) = match result {
        Ok(Ok(value)) => value,
        Ok(Err(error)) => return unavailable("read", error),
        Err(error) => return unavailable("read", format!("worker failed: {error}")),
    };
    let output = ClipboardReadOutput {
        supported: true,
        types,
        text,
        privacy_sensitive: true,
        content_redacted_from_telemetry: true,
    };
    ToolResult::text(format!(
        "Clipboard read succeeded ({} available type(s); text {}).",
        output.types.len(),
        if input.include_text {
            "requested"
        } else {
            "omitted"
        }
    ))
    .with_structured(serde_json::to_value(output).expect("clipboard output serializes"))
}

pub(crate) async fn write(
    backend: Arc<dyn ClipboardBackend>,
    input: ClipboardWriteInput,
) -> ToolResult {
    let supplied = usize::from(input.text.is_some())
        + usize::from(input.image_path.is_some())
        + usize::from(input.file_path.is_some());
    if supplied != 1 {
        return ToolResult::error(
            "clipboard_write requires exactly one of text, image_path, or file_path",
        );
    }

    let result = tokio::task::spawn_blocking(move || {
        let written_type = if let Some(text) = input.text {
            backend.write_text(text)?;
            "text"
        } else if let Some(path) = input.image_path {
            backend.write_image(&path)?;
            "image"
        } else if let Some(path) = input.file_path {
            backend.write_file_url(&path)?;
            "file_url"
        } else {
            unreachable!("exactly one clipboard value was checked above")
        };
        let types = normalize_types(backend.available_formats()?);
        Ok::<_, String>((written_type, types))
    })
    .await;

    let (written_type, types) = match result {
        Ok(Ok(value)) => value,
        Ok(Err(error)) => return unavailable("write", error),
        Err(error) => return unavailable("write", format!("worker failed: {error}")),
    };
    let output = ClipboardWriteOutput {
        supported: true,
        written_type: written_type.into(),
        types,
        privacy_sensitive: true,
        content_redacted_from_telemetry: true,
    };
    ToolResult::text(format!(
        "Clipboard write succeeded as {written_type}; inspect structuredContent.types before paste."
    ))
    .with_structured(serde_json::to_value(output).expect("clipboard output serializes"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct FakeClipboard {
        value: Mutex<Option<(String, String)>>,
    }

    struct UnavailableClipboard;

    impl ClipboardBackend for UnavailableClipboard {
        fn available_formats(&self) -> Result<Vec<String>, String> {
            Err("no display clipboard provider".into())
        }

        fn read_text(&self) -> Result<Option<String>, String> {
            Err("no display clipboard provider".into())
        }

        fn write_text(&self, _text: String) -> Result<(), String> {
            Err("no display clipboard provider".into())
        }

        fn write_image(&self, _absolute_path: &str) -> Result<(), String> {
            Err("no display clipboard provider".into())
        }

        fn write_file_url(&self, _absolute_path: &str) -> Result<(), String> {
            Err("no display clipboard provider".into())
        }
    }

    impl ClipboardBackend for FakeClipboard {
        fn available_formats(&self) -> Result<Vec<String>, String> {
            Ok(self
                .value
                .lock()
                .unwrap()
                .as_ref()
                .map(|(kind, _)| vec![kind.clone(), kind.clone()])
                .unwrap_or_default())
        }

        fn read_text(&self) -> Result<Option<String>, String> {
            Ok(self
                .value
                .lock()
                .unwrap()
                .as_ref()
                .filter(|(kind, _)| kind == "text/plain")
                .map(|(_, value)| value.clone()))
        }

        fn write_text(&self, text: String) -> Result<(), String> {
            *self.value.lock().unwrap() = Some(("text/plain".into(), text));
            Ok(())
        }

        fn write_image(&self, absolute_path: &str) -> Result<(), String> {
            *self.value.lock().unwrap() = Some(("image/png".into(), absolute_path.into()));
            Ok(())
        }

        fn write_file_url(&self, absolute_path: &str) -> Result<(), String> {
            *self.value.lock().unwrap() = Some(("text/uri-list".into(), absolute_path.into()));
            Ok(())
        }
    }

    #[tokio::test]
    async fn text_round_trip_returns_types_and_privacy_metadata() {
        let backend: Arc<dyn ClipboardBackend> = Arc::new(FakeClipboard::default());
        let write = write(
            backend.clone(),
            serde_json::from_value(serde_json::json!({"text": "private value"})).unwrap(),
        )
        .await;
        assert_ne!(write.is_error, Some(true));
        assert_eq!(
            write.structured_content.as_ref().unwrap()["types"],
            serde_json::json!(["text/plain"])
        );

        let read = read(
            backend,
            serde_json::from_value(serde_json::json!({"include_text": true})).unwrap(),
        )
        .await;
        let output = read.structured_content.unwrap();
        assert_eq!(output["text"], "private value");
        assert_eq!(output["privacy_sensitive"], true);
        assert_eq!(output["content_redacted_from_telemetry"], true);
    }

    #[tokio::test]
    async fn write_requires_exactly_one_value() {
        for args in [
            serde_json::json!({}),
            serde_json::json!({"text": "x", "file_path": "/tmp/x"}),
        ] {
            let result = write(
                Arc::new(FakeClipboard::default()),
                serde_json::from_value(args).unwrap(),
            )
            .await;
            assert_eq!(result.is_error, Some(true));
        }
    }

    #[tokio::test]
    async fn unavailable_backend_returns_an_explicit_content_free_status() {
        let result = read(
            Arc::new(UnavailableClipboard),
            serde_json::from_value(serde_json::json!({})).unwrap(),
        )
        .await;
        assert_eq!(result.is_error, Some(true));
        let output = result.structured_content.unwrap();
        assert_eq!(output["supported"], false);
        assert_eq!(output["status"], "unavailable");
        assert_eq!(output["error_code"], "clipboard_unavailable");
        assert_eq!(output["content_redacted_from_telemetry"], true);
        assert!(output
            .to_string()
            .find("no display clipboard provider")
            .is_none());
    }
}
