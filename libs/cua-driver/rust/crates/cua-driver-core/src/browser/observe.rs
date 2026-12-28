// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One read of an exact, already bound tab. Hold the same turn as
//! `browser_cdp` across the tree, renderer observation and image.
use super::{
    session::{refuse, BrowserEngine, BrowserRefusalCode as Code, Caller, Window},
    tools::{blocked, failure, invalid_arguments},
    view::{is_internal_view_params, view_params, MAX_VIEW_QUERY_CHARS},
};
use crate::{
    capture_runtime::{CaptureService, CaptureTarget},
    protocol::{Content, ToolResult},
    region::Region,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{collections::HashMap, fmt::Write};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Observation {
    pub refresh_target_id: Option<String>,
    tab_id: Option<String>,
    #[serde(default)]
    include_snapshot: bool,
    query: Option<String>,
    #[serde(default)]
    include_screenshot: bool,
    region: Option<Region>,
}

fn invalid(reason: &str) -> ToolResult {
    invalid_arguments("get_browser_state", reason)
}
fn unavailable(detail: impl ToString) -> ToolResult {
    refuse(Code::BrowserActionUnavailable, detail.to_string()).into()
}

impl Observation {
    pub fn decode(args: &Value) -> Result<Self, ToolResult> {
        let fields = args.as_object().into_iter().flatten().filter(|(k, _)| {
            !k.starts_with('_') && !matches!(k.as_str(), "pid" | "window_id" | "session")
        });
        let mut options = serde_json::Map::new();
        for (key, value) in fields {
            if value.is_null() {
                return Err(invalid(&format!("{key} cannot be null")));
            }
            options.insert(key.clone(), value.clone());
        }
        let request: Self =
            serde_json::from_value(Value::Object(options)).map_err(|e| invalid(&e.to_string()))?;
        if [&request.tab_id, &request.refresh_target_id]
            .into_iter()
            .flatten()
            .any(|id| id.trim().is_empty())
        {
            return Err(invalid(
                "tab_id and refresh_target_id must be non-empty when provided",
            ));
        }
        if request
            .query
            .as_ref()
            .is_some_and(|q| q.chars().count() > MAX_VIEW_QUERY_CHARS)
        {
            return Err(invalid("query exceeds 256 characters"));
        }
        if let Some(region) = request.region {
            if !request.include_screenshot {
                return Err(invalid("region requires include_screenshot"));
            }
            region.check((f64::MAX, f64::MAX))?;
        }
        Ok(request)
    }

    pub async fn read(
        self,
        engine: &BrowserEngine,
        caller: &Caller,
        window: &Window,
        captures: &CaptureService,
        reply: &mut Value,
    ) -> Result<Option<Content>, ToolResult> {
        let snapshot = self.include_snapshot || self.query.is_some();
        if self.tab_id.is_none() && !snapshot && !self.include_screenshot {
            return Ok(None);
        }
        let tab = window
            .tabs
            .iter()
            .find(|tab| match &self.tab_id {
                Some(id) => tab.tab_id == *id,
                None => tab.active == Some(true) || window.tabs.len() == 1,
            })
            .ok_or_else(|| {
                refuse(
                    Code::BrowserTabNotFound,
                    "No matching tab in this window. Select a tab_id from get_browser_state.",
                )
            })?;
        reply["tab_id"] = json!(tab.tab_id);
        if !snapshot && !self.include_screenshot {
            return Ok(None);
        }
        let cdp = &window.cdp;
        let page = cdp.page(&tab.target).await.map_err(unavailable)?;
        let _turn = page.turn.lock().await;
        let stale = || {
            refuse(
                Code::BrowserBindingStale,
                "The document changed during observation. Read the tab again.",
            )
        };
        let epoch = page.settled(None).await.ok_or_else(stale)?;
        engine
            .authorize_origin(&caller.restrictions, cdp, tab)
            .await?;
        let read = async |method: &str, params: Value| {
            if let Some(dialog) = page.dialog() {
                return Err(blocked(&dialog));
            }
            let result = cdp
                .call_until_dialog(&page, method, params)
                .await
                .map_err(|open| blocked(&open))?
                .map_err(unavailable)?;
            if let Some(message) = failure(method, &result) {
                return Err(unavailable(message));
            }
            if page.epoch() != Some(epoch) {
                return Err(stale().into());
            }
            Ok(result)
        };
        if snapshot {
            let query = self.query.as_deref();
            let params = view_params(query);
            if !is_internal_view_params(&params) {
                return Err(invalid("invalid page query"));
            }
            let tree = read("Accessibility.getFullAXTree", json!({})).await?;
            let view = read("Runtime.evaluate", params).await?;
            reply["snapshot"] = Value::String(format_tree(&tree, &view["result"]["value"], query)?);
        }
        let shot = if self.include_screenshot {
            let metrics = read("Page.getLayoutMetrics", json!({})).await?;
            let (params, native) = screenshot(&metrics, self.region)?;
            let mut image = read("Page.captureScreenshot", params).await?;
            let Value::String(data) = image["data"].take() else {
                return Err(unavailable("Chrome did not return a PNG"));
            };
            Some((data, native))
        } else {
            None
        };
        // A navigation or a revoked binding must not publish any of these
        // pixels to the session, even if every CDP command succeeded.
        engine
            .authorize_origin(&caller.restrictions, cdp, tab)
            .await?;
        engine.tab(&caller.session, &window.id, &tab.tab_id)?;
        if page.epoch() != Some(epoch) {
            return Err(stale().into());
        }
        reply["nav_epoch"] = json!(epoch);
        let Some((data, native)) = shot else {
            return Ok(None);
        };
        let png = STANDARD.decode(&data).map_err(unavailable)?;
        let (w, h) = crate::image_utils::png_dimensions(&png).map_err(unavailable)?;
        let target = CaptureTarget::BrowserTab {
            target_id: window.id.clone(),
            tab_id: tab.tab_id.clone(),
        };
        let id = captures
            .register_region(
                Some(&caller.session),
                target,
                png,
                (w, h),
                native,
                self.region,
            )
            .map_err(unavailable)?;
        reply["capture_id"] = json!(id);
        reply["screenshot_width"] = json!(w);
        reply["screenshot_height"] = json!(h);
        reply["screenshot_region"] = json!(self.region.unwrap_or_else(|| Region::full(native)));
        crate::element_frame::publish_coordinate_space(reply, w, h);
        Ok(Some(Content::image_png(data)))
    }
}

/// Bound the internal clip to the visible viewport. CDP's clip counts from
/// the document origin, but callers and Input.dispatchMouseEvent use CSS
/// pixels relative to the viewport.
fn screenshot(metrics: &Value, region: Option<Region>) -> Result<(Value, (u32, u32)), ToolResult> {
    let viewport = &metrics["cssVisualViewport"];
    let dimension = |key: &str| {
        viewport[key]
            .as_f64()
            .filter(|v| *v > 0. && *v <= 16384.)
            .ok_or_else(|| unavailable("No usable Chrome viewport"))
    };
    let (w, h) = (dimension("clientWidth")?, dimension("clientHeight")?);
    let mut params = json!({"format":"png","fromSurface":true,"captureBeyondViewport":false});
    if let Some(r) = region {
        r.check((w, h))?;
        let offset = |key: &str| {
            viewport[key]
                .as_f64()
                .ok_or_else(|| unavailable("No Chrome viewport origin"))
        };
        params["clip"] = json!({"x":r.x+offset("pageX")?,"y":r.y+offset("pageY")?,"width":r.width,"height":r.height,"scale":1});
    }
    Ok((params, (w.ceil() as u32, h.ceil() as u32)))
}

/// Chrome can return nodes in breadth-first order. Take sibling order from
/// childIds, falling back to parentId for partial trees. Claim each node
/// once, so malformed links cannot make a traversal from a root cycle.
fn hierarchy(nodes: &[Value]) -> (Vec<Vec<usize>>, Vec<usize>) {
    let ids: HashMap<_, _> = nodes
        .iter()
        .enumerate()
        .filter_map(|(i, n)| Some((n["nodeId"].as_str()?, i)))
        .collect();
    let mut children = vec![Vec::new(); nodes.len()];
    let mut linked = vec![false; nodes.len()];
    for (i, n) in nodes.iter().enumerate() {
        for child in n["childIds"].as_array().into_iter().flatten() {
            if let Some(&j) = child.as_str().and_then(|id| ids.get(id)) {
                if i != j && !linked[j] {
                    children[i].push(j);
                    linked[j] = true;
                }
            }
        }
    }
    let mut roots = Vec::new();
    for (i, n) in nodes.iter().enumerate() {
        if linked[i] {
            continue;
        }
        match n["parentId"].as_str().and_then(|id| ids.get(id)) {
            Some(&parent) if parent != i => children[parent].push(i),
            _ => roots.push(i),
        }
    }
    (children, roots)
}

/// AX owns the order, roles, names and stable backend DOM references.
/// The pinned renderer supplements unique role/name pairs with clipped
/// viewport rectangles. Never guess between identically named controls.
fn format_tree(tree: &Value, view: &Value, query: Option<&str>) -> Result<String, ToolResult> {
    let nodes = tree["nodes"]
        .as_array()
        .ok_or_else(|| unavailable("Chrome did not return an accessibility tree"))?;
    let mut bounds = HashMap::new();
    for el in view["bounds"].as_array().into_iter().flatten() {
        if let Some(key) = el["role"].as_str().zip(el["name"].as_str()) {
            bounds
                .entry(key)
                .and_modify(|e| *e = None)
                .or_insert(Some(el));
        }
    }
    // The renderer only reports visible controls up to its byte budget.
    // An offscreen or omitted duplicate still makes an AX match ambiguous.
    let mut seen = std::collections::HashSet::new();
    for node in nodes.iter().filter(|n| n["ignored"] != true) {
        let key = node["role"]["value"]
            .as_str()
            .zip(node["name"]["value"].as_str());
        if let Some(key) = key {
            if bounds.contains_key(&key) && !seen.insert(key) {
                bounds.remove(&key);
            }
        }
    }
    let terms = query.unwrap_or_default().to_lowercase();
    let terms: Vec<_> = terms
        .split('|')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let (children, roots) = hierarchy(nodes);
    let mut stack: Vec<_> = roots.into_iter().rev().map(|i| (i, 0usize)).collect();
    let mut out = String::new();
    let mut index = 0;
    while let Some((i, level)) = stack.pop() {
        let node = &nodes[i];
        let role = node["role"]["value"].as_str().unwrap_or("");
        let name = node["name"]["value"].as_str().unwrap_or("");
        let display = node["ignored"] != true
            && !matches!(role, "" | "none" | "InlineTextBox")
            && !(role == "generic" && name.is_empty())
            && (terms.is_empty() || {
                let hay = format!("{role} {name}").to_lowercase();
                terms.iter().any(|term| hay.contains(term))
            });
        let depth = (level + usize::from(display)).min(12);
        stack.extend(children[i].iter().rev().map(|&child| (child, depth)));
        if !display {
            continue;
        }
        if out.len() >= 32_000 {
            out.push_str("… refine with query\n");
            break;
        }
        let label: String = name.chars().take(256).collect();
        let _ = write!(out, "{}[{index}] {role} {label:?}", "  ".repeat(level));
        if let Some(id) = node["backendDOMNodeId"].as_u64() {
            let _ = write!(out, " backendDOMNodeId={id}");
        }
        if let Some(Some(el)) = bounds.get(&(role, name)) {
            let _ = write!(out, " bounds={} ref={}", el["rect"], el["ref"]);
        }
        out.push('\n');
        index += 1;
    }
    out.pop();
    Ok(out)
}
