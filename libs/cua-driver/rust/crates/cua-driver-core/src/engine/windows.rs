// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::{
    action_record::{
        ActionEffect, ActionEvidence, ActionExecutionRecord, ActionTransport, ActualDelivery,
        EvidenceKind, RequestedDelivery,
    },
    call::Call,
    delivery::DeliveryMode,
    engine::apps::WindowFilter,
    os_backend::{ActivateFault, OsBackend, Refusal, WindowInventory, WindowRecord, WindowScope},
    protocol::ToolResult,
    security_prompt::PromptInput,
    tool_args::{app_filter_matches, parse_typed_input},
    wire,
};
use cua_driver_contract::{InvokeMenuInput, Platform, SetWindowFrameInput};
use serde_json::{json, Value};
use std::{cell::RefCell, collections::HashMap};

pub struct Menu {
    pub pid: u32,
    pub window_id: u64,
    pub path: Vec<String>,
    pub delivery: DeliveryMode,
    pub prompt: PromptInput,
}

impl Menu {
    pub(crate) fn parse(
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

pub(crate) async fn set_frame(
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
    /// Why it was not activated.
    pub fn refused(&self, fault: ActivateFault) -> Refusal {
        Refusal::Activate {
            target: (self.pid, self.window_id),
            fault,
        }
    }

    pub(crate) fn parse(args: &Value, platform: Platform) -> Result<Self, ToolResult> {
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

pub(crate) async fn list<B: OsBackend>(
    os: &B,
    filter: WindowFilter,
) -> Result<ToolResult, ToolResult> {
    let os = os.clone();
    let inventory = crate::desktop_state::spawn_blocking(move || inventory(&os, &filter))
        .await
        .map_err(Refusal::task)??;
    Ok(wire::window_list(B::PLATFORM, inventory))
}

fn inventory<B: OsBackend>(os: &B, filter: &WindowFilter) -> Result<WindowInventory, Refusal> {
    let names = RefCell::new(HashMap::new());
    let own = std::process::id();
    let wanted = |pid: u32, app: &str| {
        // The driver's own windows (the agent cursor overlay) are no targets.
        if pid == own && B::PLATFORM != Platform::Linux {
            return false;
        }
        let Some(filter) = &filter.app else {
            return true;
        };
        let mut names = names.borrow_mut();
        let known = names.entry(pid).or_insert_with(|| os.app_names(pid));
        let named: Vec<_> = std::iter::once(app)
            .chain(known.names.iter().map(String::as_str))
            .collect();
        app_filter_matches(filter, &named, known.bundle_id.as_deref())
    };
    let mut found = os.windows(WindowScope {
        pid: filter.pid,
        on_screen_only: filter.on_screen_only,
        wanted: &wanted,
    })?;
    found.windows.retain(|window| {
        (window.on_screen || !filter.on_screen_only)
            && wanted(window.pid.map_or(0, |pid| pid.0), &window.app)
    });
    dense_z(&mut found.windows);
    if let Some(pid) = filter.pid.filter(|_| found.windows.is_empty()) {
        if B::PLATFORM == Platform::Windows {
            found.notes.push(wire::no_window_of(pid, os.front_app()));
        }
    }
    Ok(found)
}

/// Renumber the windows whose order is known from 0 without gaps, highest in
/// front. Adapters number before the filters ran, and by their own values.
/// Equal values keep their place in the list, which is front to back.
pub(crate) fn dense_z(windows: &mut [WindowRecord]) {
    let mut order: Vec<_> = (0..windows.len())
        .filter(|&slot| windows[slot].z_index.is_some())
        .collect();
    order.sort_by_key(|&slot| (windows[slot].z_index, std::cmp::Reverse(slot)));
    for (z, slot) in order.into_iter().enumerate() {
        windows[slot].z_index = Some(z);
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

    #[test]
    fn order_is_dense_from_zero_and_unknown_order_stays_unknown() {
        use crate::os_backend::{Pid, WindowDetail, WindowId};
        let rank = |order: &[Option<usize>]| {
            let mut windows: Vec<_> = order
                .iter()
                .map(|&z_index| WindowRecord {
                    id: WindowId(1),
                    pid: Some(Pid(1)),
                    app: String::new(),
                    title: String::new(),
                    frame: crate::accessibility::Frame::Pixels(0, 0, 1, 1),
                    on_screen: true,
                    z_index,
                    native: WindowDetail::Linux,
                })
                .collect();
            dense_z(&mut windows);
            windows.iter().map(|w| w.z_index).collect::<Vec<_>>()
        };
        assert_eq!(
            rank(&[Some(0), Some(4), None, Some(9)]),
            [Some(0), Some(1), None, Some(2)]
        );
        assert_eq!(
            rank(&[Some(7), Some(7), Some(2)]),
            [Some(2), Some(1), Some(0)]
        );
        assert_eq!(rank(&[None, None]), [None, None]);
    }
}
