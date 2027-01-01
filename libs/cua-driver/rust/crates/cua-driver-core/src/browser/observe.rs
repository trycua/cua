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

fn node_description<'a>(node: &'a Value, name: &str) -> &'a str {
    node.get("description")
        .and_then(|desc| desc.get("value"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|desc| !desc.is_empty() && *desc != name.trim())
        .unwrap_or("")
}

fn eligible_node(node: &Value) -> Option<(&str, &str, &str)> {
    if node["ignored"] == true {
        return None;
    }
    let role = node["role"]["value"].as_str().unwrap_or("");
    if matches!(role, "" | "none" | "InlineTextBox") {
        return None;
    }
    let name = node["name"]["value"].as_str().unwrap_or("");
    let desc = node_description(node, name);
    if role == "generic" && name.is_empty() && desc.is_empty() {
        return None;
    }
    Some((role, name, desc))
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
    let matches_text = |text: &str| {
        if terms.is_empty() {
            return true;
        }
        let hay = text.to_lowercase();
        terms.iter().any(|term| hay.contains(term))
    };
    let matches_role_name = |role: &str, name: &str| {
        if name.is_empty() {
            matches_text(role)
        } else {
            matches_text(&format!("{role} {name}"))
        }
    };
    let (children, roots) = hierarchy(nodes);
    let mut stack: Vec<_> = roots
        .into_iter()
        .rev()
        .map(|i| (i, 0usize, false))
        .collect();
    let mut out = String::new();
    let mut index = 0;
    while let Some((i, level, parent_desc_matched)) = stack.pop() {
        let node = &nodes[i];
        let Some((role, name, desc)) = eligible_node(node) else {
            stack.extend(children[i].iter().rev().map(|&child| (child, level, false)));
            continue;
        };
        let desc_matched = !terms.is_empty() && !desc.is_empty() && matches_text(desc);
        let display = terms.is_empty()
            || desc_matched
            || (parent_desc_matched && role == "StaticText" && !name.trim().is_empty())
            || matches_role_name(role, name)
            || (!desc.is_empty()
                && children[i].iter().any(|&child| {
                    eligible_node(&nodes[child])
                        .is_some_and(|(c_role, c_name, _)| matches_role_name(c_role, c_name))
                }));
        let depth = (level + usize::from(display)).min(12);
        stack.extend(
            children[i]
                .iter()
                .rev()
                .map(|&child| (child, depth, desc_matched)),
        );
        if !display {
            continue;
        }
        if out.len() >= 32_000 {
            out.push_str("… refine with query\n");
            break;
        }
        let label: String = name.chars().take(256).collect();
        let _ = write!(out, "{}[{index}] {role} {label:?}", "  ".repeat(level));
        if !desc.is_empty() {
            let text: String = desc.chars().take(256).collect();
            let _ = write!(out, " description={text:?}");
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Accessibility tree modeled directly on Chrome's `Accessibility.getFullAXTree`
    /// output for titled static text, duplicate labels with distinct titles,
    /// container titles, empty-title clearing (`<span title="">`), overridden
    /// inner titles, buttons with titles, and duplicate name/description values.
    fn tooltip_tree() -> Value {
        json!({
            "nodes": [
                {"nodeId": "1", "ignored": false, "role": {"value": "RootWebArea"}, "name": {"value": ""}, "childIds": ["2"], "backendDOMNodeId": 1},
                {"nodeId": "2", "ignored": true, "role": {"value": "none"}, "parentId": "1", "childIds": ["3", "6", "12", "20", "25", "28", "30"], "backendDOMNodeId": 2},
                // <p><span title="18 November 2026, 09:20 UTC">1 month ago</span></p>
                {"nodeId": "3", "ignored": false, "role": {"value": "paragraph"}, "name": {"value": ""}, "parentId": "2", "childIds": ["4"], "backendDOMNodeId": 3},
                {"nodeId": "4", "ignored": false, "role": {"value": "generic"}, "name": {"value": ""}, "description": {"value": "18 November 2026, 09:20 UTC"}, "parentId": "3", "childIds": ["5"], "backendDOMNodeId": 4},
                {"nodeId": "5", "ignored": false, "role": {"value": "StaticText"}, "name": {"value": "1 month ago"}, "parentId": "4", "backendDOMNodeId": 5},
                // Duplicate visible labels with distinct tooltips
                {"nodeId": "6", "ignored": false, "role": {"value": "list"}, "name": {"value": ""}, "parentId": "2", "childIds": ["7", "9"], "backendDOMNodeId": 6},
                {"nodeId": "7", "ignored": false, "role": {"value": "generic"}, "name": {"value": ""}, "description": {"value": "2026-11-18 09:20 UTC"}, "parentId": "6", "childIds": ["8"], "backendDOMNodeId": 7},
                {"nodeId": "8", "ignored": false, "role": {"value": "StaticText"}, "name": {"value": "Dup"}, "parentId": "7", "backendDOMNodeId": 8},
                {"nodeId": "9", "ignored": false, "role": {"value": "generic"}, "name": {"value": ""}, "description": {"value": "2026-11-17 14:05 UTC"}, "parentId": "6", "childIds": ["10"], "backendDOMNodeId": 9},
                {"nodeId": "10", "ignored": false, "role": {"value": "StaticText"}, "name": {"value": "Dup"}, "parentId": "9", "backendDOMNodeId": 10},
                // <p title="Outer"><span title="">Cleared</span> <span>Inherited</span> <span title="Inner">Overridden</span></p>
                {"nodeId": "12", "ignored": false, "role": {"value": "paragraph"}, "name": {"value": ""}, "description": {"value": "Outer"}, "parentId": "2", "childIds": ["13", "14", "15", "16", "17"], "backendDOMNodeId": 12},
                {"nodeId": "13", "ignored": false, "role": {"value": "StaticText"}, "name": {"value": "Cleared"}, "parentId": "12", "backendDOMNodeId": 13},
                {"nodeId": "14", "ignored": false, "role": {"value": "StaticText"}, "name": {"value": " "}, "parentId": "12", "backendDOMNodeId": 14},
                {"nodeId": "15", "ignored": false, "role": {"value": "StaticText"}, "name": {"value": "Inherited"}, "parentId": "12", "backendDOMNodeId": 15},
                {"nodeId": "16", "ignored": false, "role": {"value": "StaticText"}, "name": {"value": " "}, "parentId": "12", "backendDOMNodeId": 16},
                {"nodeId": "17", "ignored": false, "role": {"value": "generic"}, "name": {"value": ""}, "description": {"value": "Inner"}, "parentId": "12", "childIds": ["18"], "backendDOMNodeId": 17},
                {"nodeId": "18", "ignored": false, "role": {"value": "StaticText"}, "name": {"value": "Overridden"}, "parentId": "17", "backendDOMNodeId": 18},
                // <div title="BIG"><p>Para 1</p><p>Para 2</p></div>
                {"nodeId": "20", "ignored": false, "role": {"value": "generic"}, "name": {"value": ""}, "description": {"value": "BIG"}, "parentId": "2", "childIds": ["21", "23"], "backendDOMNodeId": 20},
                {"nodeId": "21", "ignored": false, "role": {"value": "paragraph"}, "name": {"value": ""}, "parentId": "20", "childIds": ["22"], "backendDOMNodeId": 21},
                {"nodeId": "22", "ignored": false, "role": {"value": "StaticText"}, "name": {"value": "Para 1"}, "parentId": "21", "backendDOMNodeId": 22},
                {"nodeId": "23", "ignored": false, "role": {"value": "paragraph"}, "name": {"value": ""}, "parentId": "20", "childIds": ["24"], "backendDOMNodeId": 23},
                {"nodeId": "24", "ignored": false, "role": {"value": "StaticText"}, "name": {"value": "Para 2"}, "parentId": "23", "backendDOMNodeId": 24},
                // <button title="Save draft">Save</button> and redundant description == name
                {"nodeId": "25", "ignored": false, "role": {"value": "button"}, "name": {"value": "Save"}, "description": {"value": "Save draft"}, "parentId": "2", "childIds": ["26"], "backendDOMNodeId": 25},
                {"nodeId": "26", "ignored": false, "role": {"value": "StaticText"}, "name": {"value": "Save"}, "parentId": "25", "backendDOMNodeId": 26},
                {"nodeId": "28", "ignored": false, "role": {"value": "button"}, "name": {"value": "Same"}, "description": {"value": "Same"}, "parentId": "2", "backendDOMNodeId": 28},
                // <p title="Due date"><span title="Timestamp">1 month ago</span></p>
                {"nodeId": "30", "ignored": false, "role": {"value": "paragraph"}, "name": {"value": ""}, "description": {"value": "Due date"}, "parentId": "2", "childIds": ["31"], "backendDOMNodeId": 30},
                {"nodeId": "31", "ignored": false, "role": {"value": "generic"}, "name": {"value": ""}, "description": {"value": "Timestamp"}, "parentId": "30", "childIds": ["32"], "backendDOMNodeId": 31},
                {"nodeId": "32", "ignored": false, "role": {"value": "StaticText"}, "name": {"value": "1 month ago"}, "parentId": "31", "backendDOMNodeId": 32}
            ]
        })
    }

    #[test]
    fn format_tree_exposes_tooltips_unfiltered_and_filtered() {
        let tree = tooltip_tree();
        let empty_view = json!({});

        // Unfiltered tree keeps nameless described generics and prints descriptions once.
        let full = format_tree(&tree, &empty_view, None).unwrap();
        assert!(
            full.contains(
                "generic \"\" description=\"18 November 2026, 09:20 UTC\" backendDOMNodeId=4\n      [3] StaticText \"1 month ago\" backendDOMNodeId=5"
            ),
            "{full}"
        );
        assert!(
            full.contains("description=\"2026-11-18 09:20 UTC\""),
            "{full}"
        );
        assert!(
            full.contains("description=\"2026-11-17 14:05 UTC\""),
            "{full}"
        );
        // Container title appears once on the wrapper, not repeated on nested paragraphs.
        assert_eq!(full.matches("description=\"BIG\"").count(), 1, "{full}");
        // Cleared text under <p title="Outer"> does not get a false description attribute.
        assert!(
            !full.lines().any(
                |line| line.contains("StaticText \"Cleared\"") && line.contains("description=")
            ),
            "{full}"
        );
        assert!(
            full.contains("button \"Save\" description=\"Save draft\" backendDOMNodeId=25"),
            "{full}"
        );
        // Redundant description identical to accessible name is omitted.
        assert!(
            full.lines()
                .any(|line| line.contains("button \"Same\" backendDOMNodeId=28")
                    && !line.contains("description=")),
            "{full}"
        );

        // Querying by visible static text returns its described parent row and nested text.
        let by_label = format_tree(&tree, &empty_view, Some("1 month ago")).unwrap();
        assert_eq!(
            by_label,
            "[0] generic \"\" description=\"18 November 2026, 09:20 UTC\" backendDOMNodeId=4\n  [1] StaticText \"1 month ago\" backendDOMNodeId=5\n[2] generic \"\" description=\"Timestamp\" backendDOMNodeId=31\n  [3] StaticText \"1 month ago\" backendDOMNodeId=32"
        );

        // Querying by tooltip text returns the described row and its direct static text.
        let by_tip = format_tree(&tree, &empty_view, Some("18 November 2026")).unwrap();
        assert_eq!(
            by_tip,
            "[0] generic \"\" description=\"18 November 2026, 09:20 UTC\" backendDOMNodeId=4\n  [1] StaticText \"1 month ago\" backendDOMNodeId=5"
        );

        // Duplicate visible labels each stay nested under their own distinct tooltip.
        let by_dup = format_tree(&tree, &empty_view, Some("Dup")).unwrap();
        assert_eq!(
            by_dup,
            "[0] generic \"\" description=\"2026-11-18 09:20 UTC\" backendDOMNodeId=7\n  [1] StaticText \"Dup\" backendDOMNodeId=8\n[2] generic \"\" description=\"2026-11-17 14:05 UTC\" backendDOMNodeId=9\n  [3] StaticText \"Dup\" backendDOMNodeId=10"
        );

        // Overridden inner title does not drag in the outer paragraph; outer tooltip query omits blank text and inner generic.
        let by_overridden = format_tree(&tree, &empty_view, Some("Overridden")).unwrap();
        assert_eq!(
            by_overridden,
            "[0] generic \"\" description=\"Inner\" backendDOMNodeId=17\n  [1] StaticText \"Overridden\" backendDOMNodeId=18"
        );
        let by_outer = format_tree(&tree, &empty_view, Some("Outer")).unwrap();
        assert_eq!(
            by_outer,
            "[0] paragraph \"\" description=\"Outer\" backendDOMNodeId=12\n  [1] StaticText \"Cleared\" backendDOMNodeId=13\n  [2] StaticText \"Inherited\" backendDOMNodeId=15"
        );

        // Container tooltip query returns the wrapper without exploding into nested paragraphs.
        let by_big = format_tree(&tree, &empty_view, Some("BIG")).unwrap();
        assert_eq!(
            by_big,
            "[0] generic \"\" description=\"BIG\" backendDOMNodeId=20"
        );

        // Described parent sees its described nameless generic child as visible when querying by role.
        let by_generic = format_tree(&tree, &empty_view, Some("generic")).unwrap();
        assert!(
            by_generic.contains("paragraph \"\" description=\"Due date\" backendDOMNodeId=30\n  [")
                && by_generic
                    .contains("generic \"\" description=\"Timestamp\" backendDOMNodeId=31"),
            "{by_generic}"
        );
    }
}
