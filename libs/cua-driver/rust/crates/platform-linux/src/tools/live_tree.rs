// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Private SDK dispatch for the live host. Keep row expansion distinct
//! from clicking, editing or opening the selection in a tree table.

use super::impl_::{
    attach_focus_guard, foreground_budget, input_error_result, prove_token_element,
    refuse_if_disabled, spawn_blocking_bounded, ToolState,
};
use crate::input::focus_guard;
use async_trait::async_trait;
use cua_driver_core::{
    element_token::ResolvedElement,
    protocol::ToolResult,
    tool::{Tool, ToolDef},
};
use serde_json::{json, Value};
use std::sync::{Arc, LazyLock};

pub(super) struct LiveTree(pub Arc<ToolState>);

#[async_trait]
impl Tool for LiveTree {
    fn def(&self) -> &ToolDef {
        static DEF: LazyLock<ToolDef> = LazyLock::new(|| ToolDef {
            name: "live_tree".into(),
            description: "Navigate a GTK tree or select a named cell in a native spreadsheet."
                .into(),
            input_schema: json!({
                "type":"object","required":["pid","window_id","element_token","action"],
                "properties":{
                    "pid":{"type":"integer"}, "window_id":{"type":"integer"},
                    "session":cua_driver_core::tool_schema::session_schema(),
                    "element_token":cua_driver_core::tool_schema::element_token_schema(),
                    "delivery_mode":crate::input::delivery::delivery_mode_schema(),
                    "action":{"type":"string","enum":["expand","collapse","open","select","tab"]},
                    "selected_tab":cua_driver_core::tool_schema::element_token_schema(),
                    "readout":cua_driver_core::tool_schema::element_token_schema(),
                    "name":{"type":"string","maxLength":10},
                    "position":{"type":"array","items":{"type":"integer","minimum":0},"minItems":2,"maxItems":2}
                },"additionalProperties":false
            }),
            read_only: false,
            destructive: true,
            idempotent: false,
            open_world: true,
        });
        &DEF
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let (Some(pid), Some(xid), Some(action)) = (
            args["pid"].as_u64().and_then(|p| u32::try_from(p).ok()),
            args["window_id"].as_u64(),
            args["action"].as_str(),
        ) else {
            return ToolResult::error("missing live tree target");
        };
        let resolve = async |args: &Value, role: &str| {
            let resolved = match self.0.snapshots.resolve(pid as i32, args)? {
                r @ ResolvedElement::Element { window_id, .. } if window_id == xid => r,
                _ => return Err(ToolResult::error("navigation requires the current window")),
            };
            let t = match prove_token_element(pid, &resolved, "live_tree").await? {
                // The document heuristic includes native spreadsheets.
                // sheet::select checks the toolkit and the actual parent role.
                Some(t)
                    if t.observed.role == role
                        && (role == "table" || !t.observed.in_web_content) =>
                {
                    t
                }
                _ => return Err(ToolResult::error(format!("expected native {role}"))),
            };
            if let Some(e) = refuse_if_disabled(pid, &resolved, "live_tree").await {
                return Err(e);
            }
            Ok(t)
        };
        let role = match action {
            "select" => "table",
            "tab" => "page tab",
            _ => "table cell",
        };
        let row = match resolve(&args, role).await {
            Ok(t) => t,
            Err(e) => return e,
        };
        let cell = if action == "select" {
            let (Some(name), Ok(at)) = (
                args["name"].as_str(),
                serde_json::from_value::<[i32; 2]>(args["position"].clone()),
            ) else {
                return ToolResult::error("missing cell address");
            };
            if !(crate::input::private_xvfb::enabled(pid)
                || crate::input::delivery::DeliveryMode::from_args(&args).is_foreground())
                || !(0..1048576).contains(&at[0])
                || !(0..16384).contains(&at[1])
            {
                return ToolResult::error("cell navigation unavailable");
            }
            let mut field = args.clone();
            field["element_token"] = args["readout"].clone();
            let field = match resolve(&field, "text").await {
                Ok(t) => t,
                Err(e) => return e,
            };
            let tab = if let Some(token) = args.get("selected_tab") {
                let mut selected = args.clone();
                selected["element_token"] = token.clone();
                match resolve(&selected, "page tab").await {
                    Ok(t) => Some(t),
                    Err(e) => return e,
                }
            } else {
                None
            };
            Some((field, tab, at, name.to_owned()))
        } else {
            None
        };
        if let Err(e) = focus_guard::live::before_direct_input(pid, Some(xid)).await {
            return input_error_result(e);
        }
        let command = action.to_owned();
        let receipt = match &cell {
            Some((_, _, _, name)) => format!("Address field confirms {name}."),
            None if action == "tab" => format!("Selected tab [{}]. Check the new view.", row.index),
            None => format!("Tree {action} on [{}]. Check the new view.", row.index),
        };
        let result = spawn_blocking_bounded("tree row", foreground_budget(0), move || {
            focus_guard::guarded(Some(pid), || {
                if let Some((field, tab, at, name)) = cell {
                    crate::atspi::native::sheet::select(
                        row.object()?,
                        field.object()?,
                        tab.as_ref().map(|t| t.object()).transpose()?,
                        at,
                        &name,
                        pid,
                        xid,
                    )
                } else if command == "tab" {
                    if crate::atspi::native::tree::select_tab(row.object()?, pid, xid)? {
                        Ok(true)
                    } else {
                        anyhow::bail!("tab selection unavailable")
                    }
                } else {
                    crate::atspi::native::tree::perform(row.object()?, &command, pid, xid)
                }
            })
        })
        .await;
        match result {
            Ok(Ok((verified, guard))) => attach_focus_guard(
                ToolResult::text(receipt).with_structured(json!({
                    "path":"ax", "verified":verified,
                    "effect":if verified {"confirmed"} else {"unverifiable"}
                })),
                guard.as_ref(),
            ),
            Ok(Err(e)) if e.is::<crate::atspi::native::CachedElementGone>() => {
                ToolResult::error("stale_element_token: the grid or row changed. Use the new view.")
                    .with_structured(json!({"code":"stale_element_token", "effect":"none"}))
            }
            Ok(Err(e)) => input_error_result(e),
            Err(e) => ToolResult::error(format!("Tree action interrupted: {e}")),
        }
    }
}
