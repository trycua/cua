// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::{OsBackend, Refusal};
use crate::{
    action_record::{
        ActionEffect, ActionEvidence, ActionExecutionRecord, ActionTransport, ActualDelivery,
        EvidenceKind, RequestedDelivery,
    },
    call::Call,
    delivery::DeliveryMode,
    protocol::ToolResult,
    security_prompt::PromptInput,
    tool_args::parse_typed_input,
};
use cua_driver_contract::{InvokeMenuInput, Platform, SetWindowFrameInput, WindowKind};
use serde_json::{json, Value};

pub struct Menu {
    pub pid: u32,
    pub window_id: u64,
    pub path: Vec<String>,
    pub delivery: DeliveryMode,
    pub prompt: PromptInput,
}

impl Menu {
    pub(super) fn parse(
        mut args: Value,
        default_window: impl FnOnce(u32) -> Option<u64>,
    ) -> Result<Self, Refusal> {
        let prompt = PromptInput::from_args(&args);
        let delivery = DeliveryMode::from_args(&args);
        if args["window_id"].is_null() {
            let pid = args["pid"].as_u64().and_then(|pid| pid.try_into().ok());
            if let Some(window) = pid.and_then(default_window) {
                args["window_id"] = window.into();
            }
        }
        let input: InvokeMenuInput = parse_typed_input("invoke_menu", args)?;
        if !(1..=16).contains(&input.path.len()) {
            return Err(menu_refusal(
                "invoke_menu: path must contain between 1 and 16 segments",
            ));
        }
        let path = input
            .path
            .into_iter()
            .enumerate()
            .map(|(index, segment)| {
                let segment = segment.trim();
                if segment.is_empty() {
                    Err(menu_refusal(format!(
                        "invoke_menu: path segment {index} is empty"
                    )))
                } else {
                    Ok(segment.to_owned())
                }
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            pid: input.pid,
            window_id: input.window_id,
            path,
            delivery,
            prompt,
        })
    }
}

pub fn menu_refusal(message: impl Into<String>) -> Refusal {
    let message = message.into();
    let refusal = json!({"code": "menu_path_unavailable", "message": message});
    Refusal::reported(message, json!({"status": "refused", "refusal": refusal}))
}

pub struct FrameReadback {
    pub transport: ActionTransport,
    pub confirmed: bool,
    pub changed: bool,
    pub evidence: Option<&'static str>,
    pub detail: String,
}

impl FrameReadback {
    pub fn record(self) -> ActionExecutionRecord {
        // Without a readback nothing is known; one that shows no change is
        // stronger evidence of a no-op than of an unknown outcome.
        let effect = match (self.evidence.is_some(), self.confirmed, self.changed) {
            (true, true, _) => ActionEffect::Confirmed,
            (true, false, false) => ActionEffect::SuspectedNoop,
            _ => ActionEffect::Unverifiable,
        };
        let mut record = ActionExecutionRecord::builder(
            effect,
            self.transport,
            RequestedDelivery::NotApplicable,
        )
        .actual_delivery(ActualDelivery::NotApplicable)
        .detail(self.detail);
        if let Some(detail) = self.evidence {
            record = record.evidence(ActionEvidence {
                kind: EvidenceKind::ValueReadback,
                detail: detail.into(),
            });
        }
        record.build().expect("set_window_frame record is valid")
    }
}

pub(super) async fn set_frame(
    os: &impl OsBackend,
    input: SetWindowFrameInput,
) -> Result<ToolResult, ToolResult> {
    if [input.x, input.y, input.width, input.height]
        .iter()
        .any(|v| !v.is_finite())
        || input.width <= 0.0
        || input.height <= 0.0
    {
        return Err(ToolResult::error(
            "set_window_frame: x/y must be finite and width/height must be finite positive numbers",
        ));
    }
    let os = os.clone();
    let outcome = crate::desktop_state::spawn_blocking(move || os.set_frame(input))
        .await
        .map_err(|err| ToolResult::error(format!("set_window_frame: blocking task failed: {err}")))?
        .map_err(|err| ToolResult::error(format!("set_window_frame: {err}")))?;
    Ok(ToolResult::text(if outcome.confirmed {
        "Set and verified the requested window frame."
    } else if outcome.evidence.is_none() {
        "The native window mutation was attempted, but its resulting frame could not be read back."
    } else {
        "The window frame did not settle at the requested geometry."
    })
    .with_action_record(outcome.record()))
}

pub struct ActivateWindow {
    pub pid: u32,
    pub window_id: Option<u64>,
    pub call: Call,
}

impl ActivateWindow {
    pub(super) fn parse(args: &Value, platform: Platform) -> Result<Self, ToolResult> {
        use crate::tool_args::ArgsExt;
        let pid = match args.get("pid").and_then(Value::as_i64) {
            Some(pid)
                if pid > 0
                    && (platform != Platform::Macos || pid <= i32::MAX as i64)
                    && pid <= u32::MAX as i64 =>
            {
                pid as u32
            }
            Some(pid) => {
                return Err(ToolResult::error(format!(
                    "bring_to_front: `pid` {pid} is out of range for a process identifier. Use a pid from list_windows."
                ))
                .with_structured(json!({"code":"bring_to_front_pid_out_of_range","pid":pid})))
            }
            None if platform == Platform::Linux && args.get("pid").is_none() => 0,
            None => return Err(ToolResult::error("Missing required integer field: pid")),
        };
        let window_id = args.opt_u64("window_id");
        if let Some(value) = args.get("window_id") {
            if window_id
                .is_none_or(|id| id == 0 || (platform == Platform::Macos && id > u32::MAX as u64))
            {
                return Err(ToolResult::error("bring_to_front: window_id is out of range. Use a window_id from list_windows.").with_structured(json!({
                    "code":"bring_to_front_window_id_out_of_range","pid":pid,"window_id":value,"activated":false,"request_accepted":false
                })));
            }
        }
        Ok(Self {
            pid,
            window_id,
            call: Call::parse(args),
        })
    }
}

/// The records carry the native extensions (Spaces, minimized state or
/// legacy geometry) that are also published by window observation.
#[derive(Default)]
pub struct WindowList {
    pub records: Vec<Value>,
    pub current_space_id: Option<u64>,
    pub notes: Vec<String>,
}

impl WindowList {
    pub fn summary(&self, platform: Platform) -> String {
        let total = self.records.len();
        let header = match platform {
            Platform::Linux => format!("Found {total} windows:"),
            Platform::Macos => format!("Found {total} window(s)."),
            Platform::Windows => {
                let pid_count = self
                    .records
                    .iter()
                    .filter_map(|r| r["pid"].as_u64())
                    .collect::<std::collections::HashSet<_>>()
                    .len();
                let on_screen = self
                    .records
                    .iter()
                    .filter(|r| r["is_on_screen"] == true)
                    .count();
                format!(
                    "✅ Found {total} window(s) across {pid_count} app(s); {on_screen} on-screen. \
                (SkyLight Space SPIs unavailable — on_current_space / space_ids omitted.)"
                )
            }
        };
        let mut lines = vec![header];
        if platform == Platform::Windows {
            lines.extend_from_slice(&self.notes);
        }
        for row in &self.records {
            let title = row["title"].as_str().unwrap_or_default();
            let app = row["app_name"].as_str().unwrap_or_default();
            let id = &row["window_id"];
            let pid = row["pid"]
                .as_u64()
                .map(|pid| pid.to_string())
                .unwrap_or_else(|| "?".into());
            if platform == Platform::Linux {
                let app = if app.is_empty() {
                    String::new()
                } else {
                    format!(" app={app}")
                };
                let bounds = &row["bounds"];
                lines.push(format!(
                    "  window_id={id} pid={pid} \"{title}\" {}x{}+{}+{}{app}",
                    bounds["width"], bounds["height"], bounds["x"], bounds["y"]
                ));
                continue;
            }
            let title = if title.is_empty() {
                "(no title)".to_owned()
            } else {
                format!("\"{title}\"")
            };
            let tag = if row["is_on_screen"] == true {
                ""
            } else {
                " [off-screen]"
            };
            let kind = match WindowKind::from_tag(row["kind"].as_str()) {
                WindowKind::SharingIndicator => " [window-sharing indicator]",
                WindowKind::TransientPopup => " [passive popup]",
                _ => "",
            };
            lines.push(format!(
                "- {app} (pid {pid}) {title} [window_id: {id}]{tag}{kind}"
            ));
        }
        if platform != Platform::Windows {
            lines.extend_from_slice(&self.notes);
        }
        lines.join("\n")
    }

    pub(super) fn finish(self, platform: Platform) -> ToolResult {
        let summary = self.summary(platform);
        let mut data = json!({});
        if platform != Platform::Linux {
            data["current_space_id"] = json!(self.current_space_id);
        }
        if platform == Platform::Windows {
            data["_legacy_windows"] = Value::Array(
                self.records
                    .iter()
                    .map(|row| {
                        let mut flat = row["bounds"].clone();
                        for key in ["window_id", "pid", "title", "is_on_screen", "minimized"] {
                            flat[key] = row[key].clone();
                        }
                        flat
                    })
                    .collect(),
            );
        }
        data["windows"] = Value::Array(self.records);
        ToolResult::text(summary).with_structured(data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_readback_never_claims_unobserved_success() {
        let effect = |confirmed, changed, evidence| {
            let readback = FrameReadback {
                transport: ActionTransport::WindowsSetWindowPos,
                confirmed,
                changed,
                evidence,
                detail: String::new(),
            };
            readback.record().effect
        };
        let read = Some("frame");
        assert_eq!(effect(true, false, read), ActionEffect::Confirmed);
        assert_eq!(effect(false, true, read), ActionEffect::Unverifiable);
        assert_eq!(effect(false, false, read), ActionEffect::SuspectedNoop);
        assert_eq!(effect(false, false, None), ActionEffect::Unverifiable);
        assert_eq!(effect(true, false, None), ActionEffect::Unverifiable);
    }

    #[test]
    fn menu_trims_labels_and_rejects_empty_or_unbounded_paths() {
        let parse = |path: Value| {
            Menu::parse(json!({"pid":1, "path":path}), |pid| {
                Some(u64::from(pid) + 1)
            })
        };
        let menu = parse(json!([" Window ", " Left "])).unwrap();
        assert_eq!(menu.path, ["Window", "Left"]);
        assert_eq!(menu.window_id, 2, "a pid alone means the app's own window");
        for path in [json!([]), json!(["Window", "  "]), json!(vec!["X"; 17])] {
            assert!(parse(path).is_err());
        }
    }

    #[test]
    fn native_target_width_and_legacy_pid_rules_apply_before_activation() {
        let parse = |platform, args: Value| ActivateWindow::parse(&args, platform);
        let window = json!({"pid":42,"window_id":1u64<<32});
        assert!(parse(Platform::Macos, window.clone()).is_err());
        assert_eq!(
            parse(Platform::Windows, window).unwrap().window_id,
            Some(1u64 << 32)
        );
        assert_eq!(
            parse(Platform::Linux, json!({"window_id":8})).unwrap().pid,
            0
        );
        for os in [Platform::Linux, Platform::Macos, Platform::Windows] {
            for value in [json!(0), json!(-1), json!(null), json!("oops")] {
                assert!(parse(os, json!({"pid":value})).is_err());
                assert!(parse(os, json!({"pid":42,"window_id":value})).is_err());
            }
        }
    }
}
