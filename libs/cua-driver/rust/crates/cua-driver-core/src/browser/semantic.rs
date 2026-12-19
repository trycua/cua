// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Deterministic semantic browser snapshots.
//!
//! The collector joins Chrome's accessibility tree with pierced DOM metadata
//! and layout snapshot evidence. Accessibility supplies readable semantics,
//! DOM backend ids preserve exact mutation capabilities, and layout evidence
//! keeps hidden retained application state from displacing the active view.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::Value;

use super::store::{BrowserActionKind, BrowserVisibility, FrameRef, RefEntry, SemanticScope};

pub(crate) const SEMANTIC_COMPUTED_STYLES: &[&str] = &[
    "display",
    "visibility",
    "opacity",
    "pointer-events",
    "cursor",
    "position",
    "z-index",
    "overflow-x",
    "overflow-y",
];
pub(crate) const DEFAULT_SEMANTIC_NODE_BUDGET: usize = 300;
const NEAR_VIEWPORT_MARGIN: f64 = 1_000.0;
const MAX_SEMANTIC_TEXT_CHARS: usize = 1_000;

#[derive(Debug, Clone, Copy, PartialEq)]
struct Rect {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

impl Rect {
    fn from_value(value: &Value) -> Option<Self> {
        let values = value.as_array()?;
        Some(Self {
            x: values.first()?.as_f64()?,
            y: values.get(1)?.as_f64()?,
            width: values.get(2)?.as_f64()?,
            height: values.get(3)?.as_f64()?,
        })
    }

    fn scaled(self, factor: f64) -> Self {
        Self {
            x: self.x * factor,
            y: self.y * factor,
            width: self.width * factor,
            height: self.height * factor,
        }
    }

    fn has_area(self) -> bool {
        self.width > 0.0 && self.height > 0.0
    }

    fn intersects(self, other: Self) -> bool {
        self.x < other.x + other.width
            && self.x + self.width > other.x
            && self.y < other.y + other.height
            && self.y + self.height > other.y
    }

    fn expanded(self, margin: f64) -> Self {
        Self {
            x: self.x - margin,
            y: self.y - margin,
            width: self.width + margin * 2.0,
            height: self.height + margin * 2.0,
        }
    }

    fn covers(self, other: Self) -> bool {
        self.x <= other.x
            && self.y <= other.y
            && self.x + self.width >= other.x + other.width
            && self.y + self.height >= other.y + other.height
    }
}

#[derive(Debug, Clone, Default)]
struct DomMeta {
    tag: String,
    attrs: HashMap<String, String>,
    order: usize,
    css_hidden: bool,
    transparent: bool,
    parent_backend_node_id: Option<i64>,
    frame_id: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct DomIndex {
    nodes: HashMap<i64, DomMeta>,
    pub(crate) css_hidden_count: usize,
}

#[derive(Debug, Clone, Default)]
struct LayoutMeta {
    bounds: Option<Rect>,
    client_rect: Option<Rect>,
    scroll_rect: Option<Rect>,
    styles: HashMap<String, String>,
    paint_order: Option<i64>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct LayoutIndex {
    nodes: HashMap<i64, LayoutMeta>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Viewport {
    rect: Option<Rect>,
}

#[derive(Debug, Clone)]
pub(crate) struct SemanticNode {
    pub(crate) ax_id: String,
    pub(crate) parent_ax_id: Option<String>,
    pub(crate) child_ax_ids: Vec<String>,
    pub(crate) backend_node_id: Option<i64>,
    pub(crate) role: String,
    pub(crate) name: Option<String>,
    pub(crate) value: Option<String>,
    pub(crate) states: BTreeMap<String, Value>,
    pub(crate) frame: FrameRef,
    pub(crate) visibility: BrowserVisibility,
    pub(crate) actions: Vec<BrowserActionKind>,
    pub(crate) document_order: usize,
}

// Same-process frames share an AX namespace; separate targets can reuse ids.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct AxNodeKey<'a> {
    target_id: Option<&'a str>,
    ax_id: &'a str,
}

impl SemanticNode {
    fn ax_key<'a>(&'a self, ax_id: &'a str) -> AxNodeKey<'a> {
        AxNodeKey {
            target_id: self.frame.oopif_target_id.as_deref(),
            ax_id,
        }
    }

    pub(crate) fn to_ref_entry(&self) -> Option<RefEntry> {
        let backend_node_id = self.backend_node_id?;
        Some(RefEntry {
            backend_node_id,
            node_name: self.role.clone(),
            label: self.name.clone(),
            actions: self.actions.clone(),
            visibility: Some(self.visibility),
            semantic: true,
            frame: self.frame.clone(),
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct OmissionCounts {
    pub(crate) css_hidden: usize,
    pub(crate) offscreen: usize,
    pub(crate) page_occluded: usize,
    pub(crate) no_layout: usize,
    pub(crate) unknown: usize,
    pub(crate) budget: usize,
    pub(crate) unprovable_frame: usize,
    pub(crate) not_rendered: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct SemanticPage {
    pub(crate) outline: String,
    pub(crate) selected: Vec<SemanticNode>,
    pub(crate) total_nodes: usize,
    pub(crate) next_offset: Option<usize>,
    pub(crate) omissions: OmissionCounts,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct SemanticDocument {
    pub(crate) nodes: Vec<SemanticNode>,
    pub(crate) css_hidden_dom_count: usize,
    pub(crate) unprovable_frame_count: usize,
    pub(crate) not_rendered_count: usize,
    pub(crate) complete: bool,
}

impl SemanticDocument {
    pub(crate) fn document_title(&self) -> Option<&str> {
        self.nodes
            .iter()
            .find(|node| matches!(node.role.as_str(), "rootwebarea" | "webarea"))
            .and_then(|node| node.name.as_deref())
    }

    pub(crate) fn extend(&mut self, mut other: Self) {
        let was_empty = self.nodes.is_empty();
        let offset = self.nodes.len();
        for node in &mut other.nodes {
            node.document_order += offset;
        }
        self.nodes.extend(other.nodes);
        self.css_hidden_dom_count += other.css_hidden_dom_count;
        self.unprovable_frame_count += other.unprovable_frame_count;
        self.not_rendered_count += other.not_rendered_count;
        self.complete = if was_empty {
            other.complete
        } else {
            self.complete && other.complete
        };
    }

    pub(crate) fn page(
        &self,
        offset: usize,
        budget: usize,
        query: Option<&str>,
        scope: Option<&SemanticScope>,
    ) -> SemanticPage {
        let mut candidates = scoped_indices(&self.nodes, query, scope);
        candidates.retain(|idx| {
            !matches!(
                self.nodes[*idx].visibility,
                BrowserVisibility::CssHidden | BrowserVisibility::PageOccluded
            )
        });
        candidates.sort_by_key(|idx| {
            (
                Reverse(query.map_or(0, |query| query_score(&self.nodes[*idx], query))),
                rank(&self.nodes[*idx]),
                self.nodes[*idx].document_order,
            )
        });

        let start = offset.min(candidates.len());
        let end = (start + budget.max(1)).min(candidates.len());
        let page_slice = &candidates[start..end];
        let selected = with_ancestors(&self.nodes, page_slice);
        let outline = render_outline(&self.nodes, &selected);
        let selected_nodes = page_slice
            .iter()
            .map(|idx| self.nodes[*idx].clone())
            .collect::<Vec<_>>();
        let semantic_css_hidden = self
            .nodes
            .iter()
            .filter(|node| node.visibility == BrowserVisibility::CssHidden)
            .count();
        let mut omissions = OmissionCounts {
            css_hidden: self.css_hidden_dom_count.max(semantic_css_hidden),
            unprovable_frame: self.unprovable_frame_count,
            not_rendered: self.not_rendered_count,
            ..Default::default()
        };
        for node in &self.nodes {
            match node.visibility {
                BrowserVisibility::CssHidden => {}
                BrowserVisibility::Offscreen => omissions.offscreen += 1,
                BrowserVisibility::PageOccluded => omissions.page_occluded += 1,
                BrowserVisibility::NoLayout => omissions.no_layout += 1,
                BrowserVisibility::Unknown => omissions.unknown += 1,
                BrowserVisibility::InViewport | BrowserVisibility::NearViewport => {}
            }
        }
        omissions.budget = candidates.len().saturating_sub(end);

        SemanticPage {
            outline,
            selected: selected_nodes,
            total_nodes: candidates.len(),
            next_offset: (end < candidates.len()).then_some(end),
            omissions,
        }
    }
}

impl DomIndex {
    fn is_ancestor_of(&self, ancestor: i64, mut descendant: i64) -> bool {
        let mut visited = HashSet::new();
        while visited.insert(descendant) {
            let Some(parent) = self
                .nodes
                .get(&descendant)
                .and_then(|node| node.parent_backend_node_id)
            else {
                return false;
            };
            if parent == ancestor {
                return true;
            }
            descendant = parent;
        }
        false
    }

    fn shares_dom_branch(&self, left: i64, right: i64) -> bool {
        self.is_ancestor_of(left, right) || self.is_ancestor_of(right, left)
    }
}

pub(crate) fn build_dom_index(root: &Value) -> DomIndex {
    fn walk(
        node: &Value,
        inherited_hidden: bool,
        parent_backend_node_id: Option<i64>,
        inherited_frame_id: Option<&str>,
        order: &mut usize,
        index: &mut DomIndex,
    ) {
        let node_type = node.get("nodeType").and_then(Value::as_i64).unwrap_or(0);
        let attrs = attributes(node);
        let hidden = inherited_hidden || statically_hidden(&attrs);
        let transparent = statically_transparent(&attrs)
            || parent_backend_node_id
                .and_then(|parent| index.nodes.get(&parent))
                .is_some_and(|parent| parent.transparent);
        let backend_node_id = node.get("backendNodeId").and_then(Value::as_i64);
        let frame_id = if node_type == 9 {
            node.get("frameId").and_then(Value::as_str)
        } else {
            inherited_frame_id
        };
        if let Some(backend) = backend_node_id {
            let tag = node
                .get("nodeName")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            if node_type == 1 && hidden && !inherited_hidden {
                index.css_hidden_count += 1;
            }
            index.nodes.insert(
                backend,
                DomMeta {
                    tag,
                    attrs,
                    order: *order,
                    css_hidden: hidden,
                    transparent,
                    parent_backend_node_id,
                    frame_id: frame_id.map(str::to_owned),
                },
            );
            *order += 1;
        }
        if let Some(children) = node.get("children").and_then(Value::as_array) {
            for child in children {
                walk(
                    child,
                    hidden,
                    backend_node_id.or(parent_backend_node_id),
                    frame_id,
                    order,
                    index,
                );
            }
        }
        if let Some(shadow_roots) = node.get("shadowRoots").and_then(Value::as_array) {
            for shadow_root in shadow_roots {
                if shadow_root.get("shadowRootType").and_then(Value::as_str) == Some("user-agent") {
                    continue;
                }
                walk(
                    shadow_root,
                    hidden,
                    backend_node_id.or(parent_backend_node_id),
                    frame_id,
                    order,
                    index,
                );
            }
        }
        if let Some(content_document) = node.get("contentDocument") {
            walk(
                content_document,
                hidden,
                backend_node_id.or(parent_backend_node_id),
                content_document.get("frameId").and_then(Value::as_str),
                order,
                index,
            );
        }
    }

    let mut index = DomIndex::default();
    let mut order = 0;
    walk(
        root,
        false,
        None,
        root.get("frameId").and_then(Value::as_str),
        &mut order,
        &mut index,
    );
    index
}

/// CSS pixels per DOMSnapshot layout unit. DOMSnapshot reports bounds in
/// device pixels when Chromium zooms for the device scale factor (2x on
/// Retina), while `cssVisualViewport` is in CSS pixels. The ratio comes from
/// the same page's content width in both spaces, so no scale factor is
/// assumed; without both widths it is 1.0.
fn layout_to_css_scale(snapshot: &Value, metrics: &Value) -> f64 {
    let layout_width = snapshot
        .pointer("/documents/0/contentWidth")
        .and_then(Value::as_f64);
    let css_width = metrics
        .pointer("/cssContentSize/width")
        .and_then(Value::as_f64);
    match (layout_width, css_width) {
        (Some(layout), Some(css)) if layout > 0.0 && css > 0.0 => {
            let factor = css / layout;
            if (0.1..=10.0).contains(&factor) {
                factor
            } else {
                1.0
            }
        }
        _ => 1.0,
    }
}

pub(crate) fn build_layout_index(snapshot: &Value, metrics: &Value) -> LayoutIndex {
    let css_per_unit = layout_to_css_scale(snapshot, metrics);
    let to_css = |rect: Rect| rect.scaled(css_per_unit);
    let Some(strings) = snapshot.get("strings").and_then(Value::as_array) else {
        return LayoutIndex::default();
    };
    let string_at = |idx: i64| -> Option<String> {
        usize::try_from(idx)
            .ok()
            .and_then(|idx| strings.get(idx))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };

    let mut out = LayoutIndex::default();
    let Some(documents) = snapshot.get("documents").and_then(Value::as_array) else {
        return out;
    };
    for document in documents {
        let Some(backend_ids) = document
            .pointer("/nodes/backendNodeId")
            .and_then(Value::as_array)
        else {
            continue;
        };
        let layout = document.get("layout").unwrap_or(&Value::Null);
        let node_indices = layout
            .get("nodeIndex")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let bounds = layout
            .get("bounds")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let styles = layout
            .get("styles")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let paint_orders = layout
            .get("paintOrders")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let client_rects = layout
            .get("clientRects")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let scroll_rects = layout
            .get("scrollRects")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        for (layout_idx, node_index) in node_indices.iter().enumerate() {
            let Some(node_index) = node_index.as_u64().and_then(|v| usize::try_from(v).ok()) else {
                continue;
            };
            let Some(backend) = backend_ids.get(node_index).and_then(Value::as_i64) else {
                continue;
            };
            let mut computed = HashMap::new();
            if let Some(style_indices) = styles.get(layout_idx).and_then(Value::as_array) {
                for (name, value_idx) in SEMANTIC_COMPUTED_STYLES
                    .iter()
                    .zip(style_indices.iter().filter_map(Value::as_i64))
                {
                    if let Some(value) = string_at(value_idx) {
                        computed.insert((*name).to_owned(), value);
                    }
                }
            }
            out.nodes.insert(
                backend,
                LayoutMeta {
                    bounds: bounds
                        .get(layout_idx)
                        .and_then(Rect::from_value)
                        .map(to_css),
                    client_rect: client_rects
                        .get(layout_idx)
                        .and_then(Rect::from_value)
                        .map(to_css),
                    scroll_rect: scroll_rects
                        .get(layout_idx)
                        .and_then(Rect::from_value)
                        .map(to_css),
                    styles: computed,
                    paint_order: paint_orders.get(layout_idx).and_then(Value::as_i64),
                },
            );
        }
    }
    out
}

pub(crate) fn parse_viewport(metrics: &Value) -> Viewport {
    let viewport = metrics
        .get("cssVisualViewport")
        .or_else(|| metrics.get("visualViewport"));
    let Some(viewport) = viewport else {
        return Viewport::default();
    };
    let x = viewport
        .get("pageX")
        .or_else(|| viewport.get("offsetX"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let y = viewport
        .get("pageY")
        .or_else(|| viewport.get("offsetY"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let width = viewport.get("clientWidth").and_then(Value::as_f64);
    let height = viewport.get("clientHeight").and_then(Value::as_f64);
    Viewport {
        rect: width.zip(height).map(|(width, height)| Rect {
            x,
            y,
            width,
            height,
        }),
    }
}

pub(crate) fn compose_accessibility_tree(
    ax_tree: &Value,
    dom: &DomIndex,
    layout: &LayoutIndex,
    viewport: &Viewport,
    frame: FrameRef,
) -> SemanticDocument {
    let Some(ax_nodes) = ax_tree.get("nodes").and_then(Value::as_array) else {
        return SemanticDocument {
            complete: false,
            css_hidden_dom_count: dom.css_hidden_count,
            ..Default::default()
        };
    };

    let mut nodes = Vec::new();
    for (fallback_order, ax) in ax_nodes.iter().enumerate() {
        if ax.get("ignored").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let ax_id = ax
            .get("nodeId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if ax_id.is_empty() {
            continue;
        }
        let role = ax_value_string(ax.get("role"))
            .unwrap_or_else(|| "unknown".to_owned())
            .to_ascii_lowercase();
        if role == "inlinetextbox" {
            continue;
        }
        let backend_node_id = ax.get("backendDOMNodeId").and_then(Value::as_i64);
        let dom_meta = backend_node_id.and_then(|backend| dom.nodes.get(&backend));
        let layout_meta = backend_node_id.and_then(|backend| layout.nodes.get(&backend));
        let states = ax_states(ax);
        let visibility = classify_visibility(dom_meta, layout_meta, viewport);
        let actions = action_kinds(&role, dom_meta, &states, layout_meta);
        let name = ax_value_string(ax.get("name")).and_then(clean_semantic_text);
        let value = ax_value_string(ax.get("value")).and_then(clean_semantic_text);
        let document_order = dom_meta.map_or(fallback_order, |meta| meta.order);
        nodes.push(SemanticNode {
            ax_id,
            parent_ax_id: ax
                .get("parentId")
                .and_then(Value::as_str)
                .map(str::to_owned),
            child_ax_ids: ax
                .get("childIds")
                .and_then(Value::as_array)
                .map(|ids| {
                    ids.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default(),
            backend_node_id,
            role,
            name,
            value,
            states,
            frame: frame.clone(),
            visibility,
            actions,
            document_order,
        });
    }

    supplement_dom_actions(&mut nodes, dom, layout, viewport, &frame);
    apply_page_occlusion(&mut nodes, dom, layout);
    remove_redundant_static_text(&mut nodes);
    SemanticDocument {
        nodes,
        css_hidden_dom_count: dom.css_hidden_count,
        unprovable_frame_count: 0,
        not_rendered_count: 0,
        complete: true,
    }
}

fn apply_page_occlusion(nodes: &mut [SemanticNode], dom: &DomIndex, layout: &LayoutIndex) {
    // The layout nodes that can occlude anything: painted, fixed or absolute, taking pointer
    // events, not hidden, and with an area. Few nodes qualify, so collect them once and scan
    // only them per target, walking the DOM only for an overlay that covers the target.
    let overlays: Vec<(i64, i64, Rect)> = layout
        .nodes
        .iter()
        .filter_map(|(&backend, overlay)| {
            let paint = overlay.paint_order?;
            let bounds = overlay.bounds.filter(|bounds| bounds.has_area())?;
            let positioned = overlay
                .styles
                .get("position")
                .is_some_and(|position| matches!(position.as_str(), "fixed" | "absolute"));
            let pointer = overlay
                .styles
                .get("pointer-events")
                .is_none_or(|value| value != "none");
            (positioned && pointer && !layout_hidden(overlay)).then_some((backend, paint, bounds))
        })
        .collect();
    if overlays.is_empty() {
        return;
    }
    for node in nodes {
        if node.visibility != BrowserVisibility::InViewport {
            continue;
        }
        let Some(target_backend) = node.backend_node_id else {
            continue;
        };
        let Some(target) = layout.nodes.get(&target_backend) else {
            continue;
        };
        let (Some(target_bounds), Some(target_paint)) = (target.bounds, target.paint_order) else {
            continue;
        };
        let covered = overlays.iter().any(|&(backend, paint, bounds)| {
            backend != target_backend
                && paint > target_paint
                && bounds.covers(target_bounds)
                && !dom.shares_dom_branch(backend, target_backend)
        });
        if covered {
            node.visibility = BrowserVisibility::PageOccluded;
        }
    }
}

fn supplement_dom_actions(
    nodes: &mut Vec<SemanticNode>,
    dom: &DomIndex,
    layout: &LayoutIndex,
    viewport: &Viewport,
    frame: &FrameRef,
) {
    let existing = nodes
        .iter()
        .filter_map(|node| node.backend_node_id)
        .collect::<HashSet<_>>();
    let expected_frame = frame
        .identity
        .as_ref()
        .map(|identity| identity.frame_id.as_str());
    let by_backend = nodes
        .iter()
        .filter_map(|node| Some((node.backend_node_id?, node.ax_id.clone())))
        .collect::<HashMap<_, _>>();
    let mut candidates = dom.nodes.iter().collect::<Vec<_>>();
    candidates.sort_by_key(|(_, meta)| meta.order);
    for (&backend_node_id, meta) in candidates {
        if existing.contains(&backend_node_id)
            || expected_frame.is_some_and(|expected| meta.frame_id.as_deref() != Some(expected))
        {
            continue;
        }
        let layout_meta = layout.nodes.get(&backend_node_id);
        let visibility = classify_visibility(Some(meta), layout_meta, viewport);
        if matches!(
            visibility,
            BrowserVisibility::CssHidden | BrowserVisibility::PageOccluded
        ) {
            continue;
        }
        let role = meta
            .attrs
            .get("role")
            .map(|value| value.to_ascii_lowercase())
            .unwrap_or_else(|| match meta.tag.as_str() {
                "a" => "link".to_owned(),
                "button" => "button".to_owned(),
                "input" => match meta.attrs.get("type").map(String::as_str) {
                    Some("checkbox") => "checkbox".to_owned(),
                    Some("radio") => "radio".to_owned(),
                    Some("button" | "submit" | "reset" | "image") => "button".to_owned(),
                    Some("range") => "slider".to_owned(),
                    _ => "textbox".to_owned(),
                },
                "textarea" => "textbox".to_owned(),
                "select" => "combobox".to_owned(),
                "option" => "option".to_owned(),
                "summary" => "summary".to_owned(),
                _ => "generic".to_owned(),
            });
        let mut states = BTreeMap::new();
        if meta.attrs.contains_key("disabled") {
            states.insert("disabled".to_owned(), Value::Bool(true));
        }
        let actions = action_kinds(&role, Some(meta), &states, layout_meta);
        if actions.is_empty() {
            continue;
        }
        let name = ["aria-label", "placeholder", "title", "name", "id"]
            .iter()
            .find_map(|key| meta.attrs.get(*key).cloned())
            .and_then(clean_semantic_text);
        nodes.push(SemanticNode {
            ax_id: format!("dom-{backend_node_id}"),
            parent_ax_id: meta
                .parent_backend_node_id
                .and_then(|parent| by_backend.get(&parent).cloned()),
            child_ax_ids: Vec::new(),
            backend_node_id: Some(backend_node_id),
            role,
            name,
            value: meta
                .attrs
                .get("value")
                .cloned()
                .and_then(clean_semantic_text),
            states,
            frame: frame.clone(),
            visibility,
            actions,
            document_order: meta.order,
        });
    }
}

fn attributes(node: &Value) -> HashMap<String, String> {
    node.get("attributes")
        .and_then(Value::as_array)
        .map(|attrs| {
            attrs
                .chunks_exact(2)
                .filter_map(|pair| {
                    Some((
                        pair[0].as_str()?.to_ascii_lowercase(),
                        pair[1].as_str()?.to_owned(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn statically_hidden(attrs: &HashMap<String, String>) -> bool {
    if attrs.contains_key("hidden") || attrs.get("aria-hidden").is_some_and(|v| v == "true") {
        return true;
    }
    inline_style(attrs).any(|(property, value)| hiding_style(property, value))
}

fn statically_transparent(attrs: &HashMap<String, String>) -> bool {
    inline_style(attrs).any(|(property, value)| {
        property.trim().eq_ignore_ascii_case("opacity") && hiding_style(property, value)
    })
}

fn inline_style(attrs: &HashMap<String, String>) -> impl Iterator<Item = (&str, &str)> {
    attrs
        .get("style")
        .into_iter()
        .flat_map(|style| style.split(';'))
        .filter_map(|declaration| declaration.split_once(':'))
}

fn hiding_style(property: &str, value: &str) -> bool {
    let value = value.trim().trim_end_matches("!important").trim_end();
    match property.trim().to_ascii_lowercase().as_str() {
        "display" => value.eq_ignore_ascii_case("none"),
        "visibility" => value.eq_ignore_ascii_case("hidden"),
        "opacity" => value.parse::<f64>().is_ok_and(|opacity| opacity <= 0.0),
        _ => false,
    }
}

fn layout_hidden(layout: &LayoutMeta) -> bool {
    layout
        .styles
        .iter()
        .any(|(property, value)| hiding_style(property, value))
}

fn classify_visibility(
    dom: Option<&DomMeta>,
    layout: Option<&LayoutMeta>,
    viewport: &Viewport,
) -> BrowserVisibility {
    let rendered = layout.is_some_and(|layout| layout.bounds.is_some_and(Rect::has_area));
    if dom.is_some_and(|meta| meta.transparent || (meta.css_hidden && !rendered))
        || layout.is_some_and(layout_hidden)
    {
        return BrowserVisibility::CssHidden;
    }
    let Some(layout) = layout else {
        return BrowserVisibility::Unknown;
    };
    let Some(bounds) = layout.bounds else {
        return BrowserVisibility::NoLayout;
    };
    if !bounds.has_area() {
        return BrowserVisibility::NoLayout;
    }
    let Some(viewport) = viewport.rect else {
        return BrowserVisibility::Unknown;
    };
    if bounds.intersects(viewport) {
        BrowserVisibility::InViewport
    } else if bounds.intersects(viewport.expanded(NEAR_VIEWPORT_MARGIN)) {
        BrowserVisibility::NearViewport
    } else {
        BrowserVisibility::Offscreen
    }
}

fn action_kinds(
    role: &str,
    dom: Option<&DomMeta>,
    states: &BTreeMap<String, Value>,
    layout: Option<&LayoutMeta>,
) -> Vec<BrowserActionKind> {
    if states.get("disabled").and_then(Value::as_bool) == Some(true) {
        return Vec::new();
    }
    let mut actions = Vec::new();
    if matches!(
        role,
        "button"
            | "link"
            | "checkbox"
            | "radio"
            | "switch"
            | "tab"
            | "menuitem"
            | "menuitemcheckbox"
            | "menuitemradio"
            | "option"
            | "treeitem"
            | "slider"
            | "spinbutton"
            | "combobox"
            | "listbox"
            | "summary"
    ) {
        actions.push(BrowserActionKind::Click);
    }
    let tag = dom.map(|meta| meta.tag.as_str()).unwrap_or("");
    let editable = states.get("editable").is_some_and(|value| {
        value.as_bool() == Some(true) || value.as_str().is_some_and(|value| value != "false")
    }) || dom.is_some_and(|meta| {
        meta.attrs
            .get("contenteditable")
            .is_some_and(|value| value.is_empty() || value.eq_ignore_ascii_case("true"))
    });
    let file_input = tag == "input"
        && dom.is_some_and(|meta| {
            meta.attrs
                .get("type")
                .is_some_and(|value| value.eq_ignore_ascii_case("file"))
        });
    if file_input {
        actions.push(BrowserActionKind::Upload);
    } else if matches!(role, "textbox" | "searchbox")
        || matches!(tag, "input" | "textarea")
        || editable
    {
        actions.push(BrowserActionKind::Type);
    }
    if actions.is_empty()
        && dom.is_some_and(|meta| {
            meta.attrs.contains_key("onclick")
                || meta
                    .attrs
                    .get("tabindex")
                    .is_some_and(|value| value != "-1")
                || (!matches!(meta.tag.as_str(), "html" | "body")
                    && layout.is_some_and(|layout| {
                        layout
                            .styles
                            .get("cursor")
                            .is_some_and(|cursor| cursor.eq_ignore_ascii_case("pointer"))
                            && !layout
                                .styles
                                .get("pointer-events")
                                .is_some_and(|value| value.eq_ignore_ascii_case("none"))
                    }))
        })
        && layout.is_some_and(|meta| meta.bounds.is_some_and(Rect::has_area))
    {
        actions.push(BrowserActionKind::Click);
    }
    if let Some(layout) = layout.filter(|meta| {
        meta.bounds.is_some_and(Rect::has_area)
            && !meta
                .styles
                .get("pointer-events")
                .is_some_and(|value| value.eq_ignore_ascii_case("none"))
    }) {
        if !actions.is_empty() {
            actions.push(BrowserActionKind::Pointer);
        }
        if layout_is_scrollable(layout) {
            actions.push(BrowserActionKind::Scroll);
        }
    }
    actions
}

fn layout_is_scrollable(layout: &LayoutMeta) -> bool {
    let (Some(client), Some(scroll)) = (layout.client_rect, layout.scroll_rect) else {
        return false;
    };
    let scrollable_axis = |overflow: Option<&String>, scroll_extent: f64, client_extent: f64| {
        overflow.is_some_and(|value| {
            matches!(
                value.to_ascii_lowercase().as_str(),
                "auto" | "scroll" | "overlay"
            )
        }) && scroll_extent > client_extent + 0.5
    };
    scrollable_axis(layout.styles.get("overflow-x"), scroll.width, client.width)
        || scrollable_axis(
            layout.styles.get("overflow-y"),
            scroll.height,
            client.height,
        )
}

fn ax_states(node: &Value) -> BTreeMap<String, Value> {
    const KEPT: &[&str] = &[
        "checked",
        "disabled",
        "editable",
        "expanded",
        "focused",
        "focusable",
        "pressed",
        "required",
        "selected",
    ];
    node.get("properties")
        .and_then(Value::as_array)
        .map(|properties| {
            properties
                .iter()
                .filter_map(|property| {
                    let name = property.get("name").and_then(Value::as_str)?;
                    KEPT.contains(&name).then(|| {
                        (
                            name.to_owned(),
                            property
                                .pointer("/value/value")
                                .cloned()
                                .unwrap_or(Value::Null),
                        )
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn ax_value_string(value: Option<&Value>) -> Option<String> {
    let value = value?.get("value")?;
    match value {
        Value::String(value) => Some(value.clone()),
        Value::Bool(value) => Some(value.to_string()),
        Value::Number(value) => Some(value.to_string()),
        _ => None,
    }
}

fn clean_semantic_text(value: String) -> Option<String> {
    let normalized = value
        .chars()
        .map(|ch| match ch {
            '\u{feff}' | '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{2060}' | '\u{00a0}'
            | '\u{2007}' | '\u{202f}' => ' ',
            '\u{e000}'..='\u{f8ff}' => ' ',
            _ => ch,
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if normalized.is_empty() {
        return None;
    }
    Some(normalized.chars().take(MAX_SEMANTIC_TEXT_CHARS).collect())
}

fn remove_redundant_static_text(nodes: &mut Vec<SemanticNode>) {
    let names: HashMap<String, String> = nodes
        .iter()
        .filter_map(|node| node.name.clone().map(|name| (node.ax_id.clone(), name)))
        .collect();
    nodes.retain(|node| {
        if node.role != "statictext" && node.role != "text" {
            return true;
        }
        let Some(name) = node.name.as_deref() else {
            return false;
        };
        node.parent_ax_id
            .as_ref()
            .and_then(|parent| names.get(parent))
            .is_none_or(|parent_name| parent_name != name)
    });
}

fn rank(node: &SemanticNode) -> u8 {
    let priority_context = node.states.get("focused").and_then(Value::as_bool) == Some(true)
        || matches!(node.role.as_str(), "dialog" | "alertdialog");
    if priority_context {
        return 0;
    }
    match (node.visibility, node.actions.is_empty()) {
        (BrowserVisibility::InViewport, false) => 1,
        (BrowserVisibility::InViewport, true) => 2,
        (BrowserVisibility::NearViewport, false) => 3,
        (BrowserVisibility::NearViewport, true) => 4,
        (BrowserVisibility::Unknown | BrowserVisibility::NoLayout, false) => 5,
        (BrowserVisibility::Unknown | BrowserVisibility::NoLayout, true) => 6,
        (BrowserVisibility::Offscreen, false) => 7,
        (BrowserVisibility::Offscreen, true) => 8,
        (BrowserVisibility::CssHidden | BrowserVisibility::PageOccluded, _) => 9,
    }
}

fn scoped_indices(
    nodes: &[SemanticNode],
    query: Option<&str>,
    scope: Option<&SemanticScope>,
) -> Vec<usize> {
    let by_ax_id: HashMap<AxNodeKey<'_>, usize> = nodes
        .iter()
        .enumerate()
        .map(|(idx, node)| (node.ax_key(&node.ax_id), idx))
        .collect();
    let mut allowed = HashSet::new();
    if let Some(scope) = scope {
        if let Some(root) = nodes.iter().find(|node| {
            node.backend_node_id == Some(scope.backend_node_id)
                && node.frame.oopif_target_id == scope.oopif_target_id
        }) {
            let mut stack = vec![root.ax_key(&root.ax_id)];
            while let Some(ax_id) = stack.pop() {
                if !allowed.insert(ax_id) {
                    continue;
                }
                if let Some(idx) = by_ax_id.get(&ax_id) {
                    let node = &nodes[*idx];
                    stack.extend(node.child_ax_ids.iter().map(|id| node.ax_key(id)));
                }
            }
        }
    }
    let query = query.map(|value| value.trim().to_ascii_lowercase());
    let in_scope =
        |node: &SemanticNode| scope.is_none() || allowed.contains(&node.ax_key(&node.ax_id));
    let exact_match_exists = query.as_ref().is_some_and(|query| {
        !query.is_empty()
            && nodes
                .iter()
                .any(|node| in_scope(node) && node_contains_query(node, query))
    });
    nodes
        .iter()
        .enumerate()
        .filter(|(_, node)| {
            in_scope(node)
                && query.as_ref().is_none_or(|query| {
                    query.is_empty()
                        || if exact_match_exists {
                            node_contains_query(node, query)
                        } else {
                            query_score(node, query) > 0
                        }
                })
        })
        .map(|(idx, _)| idx)
        .collect()
}

fn node_contains_query(node: &SemanticNode, query: &str) -> bool {
    node.role.to_ascii_lowercase().contains(query)
        || node
            .name
            .as_ref()
            .is_some_and(|name| name.to_ascii_lowercase().contains(query))
        || node
            .value
            .as_ref()
            .is_some_and(|value| value.to_ascii_lowercase().contains(query))
}

fn query_score(node: &SemanticNode, query: &str) -> usize {
    let query = query.trim().to_ascii_lowercase();
    if query.is_empty() {
        return 0;
    }
    if node_contains_query(node, &query) {
        return usize::MAX;
    }
    let fields = [
        Some(node.role.as_str()),
        node.name.as_deref(),
        node.value.as_deref(),
    ]
    .into_iter()
    .flatten()
    .map(str::to_ascii_lowercase)
    .collect::<Vec<_>>();
    query
        .split(|character: char| !character.is_alphanumeric())
        .filter(|term| !term.is_empty())
        .filter(|term| fields.iter().any(|field| field.contains(term)))
        .count()
}

fn with_ancestors(nodes: &[SemanticNode], selected: &[usize]) -> HashSet<usize> {
    let by_ax_id: HashMap<AxNodeKey<'_>, usize> = nodes
        .iter()
        .enumerate()
        .map(|(idx, node)| (node.ax_key(&node.ax_id), idx))
        .collect();
    let mut keep: HashSet<usize> = selected.iter().copied().collect();
    for idx in selected {
        let mut parent = nodes[*idx].parent_ax_id.as_deref();
        while let Some(parent_id) = parent {
            let Some(parent_idx) = by_ax_id.get(&nodes[*idx].ax_key(parent_id)).copied() else {
                break;
            };
            if !keep.insert(parent_idx) {
                break;
            }
            parent = nodes[parent_idx].parent_ax_id.as_deref();
        }
    }
    keep
}

fn render_outline(nodes: &[SemanticNode], selected: &HashSet<usize>) -> String {
    let by_ax_id: HashMap<AxNodeKey<'_>, usize> = nodes
        .iter()
        .enumerate()
        .map(|(idx, node)| (node.ax_key(&node.ax_id), idx))
        .collect();
    let mut ordered: Vec<usize> = selected.iter().copied().collect();
    ordered.sort_by_key(|idx| nodes[*idx].document_order);
    let mut lines = Vec::new();
    for idx in ordered {
        let node = &nodes[idx];
        if matches!(node.role.as_str(), "rootwebarea" | "webarea") {
            continue;
        }
        let mut depth = 0;
        let mut visited = HashSet::from([idx]);
        let mut parent = node.parent_ax_id.as_deref();
        while let Some(parent_id) = parent {
            let Some(parent_idx) = by_ax_id.get(&node.ax_key(parent_id)).copied() else {
                break;
            };
            if !visited.insert(parent_idx) {
                break;
            }
            if selected.contains(&parent_idx)
                && !matches!(nodes[parent_idx].role.as_str(), "rootwebarea" | "webarea")
            {
                depth += 1;
            }
            parent = nodes[parent_idx].parent_ax_id.as_deref();
        }
        let mut line = format!("{}- {}", "  ".repeat(depth), node.role);
        if let Some(name) = &node.name {
            line.push(' ');
            line.push_str(&serde_json::to_string(name).unwrap_or_else(|_| "\"\"".to_owned()));
        }
        if let Some(value) = &node.value {
            if node.name.as_deref() != Some(value) {
                line.push_str(": ");
                line.push_str(value);
            }
        }
        if !node.states.is_empty() {
            let states = node
                .states
                .iter()
                .map(|(name, value)| format!("{name}={value}"))
                .collect::<Vec<_>>()
                .join(",");
            line.push_str(&format!(" [{states}]"));
        }
        lines.push(line);
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn retina_layout_bounds_are_compared_in_css_pixels() {
        // Device-pixel DOMSnapshot (2x) against a 1000x634 CSS viewport: a
        // checkbox at device y=800 is at CSS y=400, inside the viewport.
        let snapshot = json!({
            "strings": [],
            "documents": [{
                "contentWidth": 2000.0,
                "nodes": {"backendNodeId": [7]},
                "layout": {"nodeIndex": [0], "bounds": [[20, 800, 30, 30]]}
            }]
        });
        let metrics = json!({
            "cssContentSize": {"x": 0.0, "y": 0.0, "width": 1000.0, "height": 634.0},
            "cssVisualViewport": {"pageX": 0.0, "pageY": 0.0, "clientWidth": 1000.0, "clientHeight": 634.0}
        });
        assert_eq!(layout_to_css_scale(&snapshot, &metrics), 0.5);
        let layout = build_layout_index(&snapshot, &metrics);
        let viewport = parse_viewport(&metrics);
        assert_eq!(
            classify_visibility(None, layout.nodes.get(&7), &viewport),
            BrowserVisibility::InViewport
        );
        assert_eq!(layout_to_css_scale(&snapshot, &json!({})), 1.0);
    }

    #[test]
    fn file_inputs_expose_upload_instead_of_text_typing() {
        let dom = DomMeta {
            tag: "input".into(),
            attrs: HashMap::from([("type".into(), "file".into())]),
            order: 0,
            css_hidden: false,
            transparent: false,
            parent_backend_node_id: None,
            frame_id: None,
        };
        assert_eq!(
            action_kinds("textbox", Some(&dom), &BTreeMap::new(), None),
            vec![BrowserActionKind::Upload]
        );
    }
    use crate::browser::store::{FrameIdentity, FrameKind, FrameRef};

    fn frame() -> FrameRef {
        FrameRef::main_unproven()
    }

    fn document_in_frame(frame_id: &str, ax: Value) -> SemanticDocument {
        compose_accessibility_tree(
            &ax,
            &DomIndex::default(),
            &LayoutIndex::default(),
            &Viewport::default(),
            FrameRef {
                kind: if frame_id == "main" {
                    FrameKind::Main
                } else {
                    FrameKind::Oopif
                },
                oopif_target_id: (frame_id != "main").then(|| format!("target-{frame_id}")),
                identity: Some(FrameIdentity {
                    frame_id: frame_id.into(),
                    loader_id: format!("loader-{frame_id}"),
                }),
            },
        )
    }

    fn main_scope(backend_node_id: i64) -> SemanticScope {
        SemanticScope {
            oopif_target_id: None,
            backend_node_id,
        }
    }

    #[test]
    fn scoped_container_keeps_same_process_iframe_content() {
        let mut document = document_in_frame(
            "main",
            json!({"nodes": [
                {"nodeId": "1", "role": {"value": "group"},
                 "name": {"value": "Container"}, "backendDOMNodeId": 101,
                 "childIds": ["2"]},
                {"nodeId": "2", "parentId": "1", "role": {"value": "Iframe"},
                 "name": {"value": "Embedded frame"}, "backendDOMNodeId": 102,
                 "childIds": ["3"]}
            ]}),
        );
        let child = compose_accessibility_tree(
            &json!({"nodes": [
                {"nodeId": "3", "parentId": "2", "role": {"value": "RootWebArea"},
                 "childIds": ["4"]},
                {"nodeId": "4", "parentId": "3", "role": {"value": "button"},
                 "name": {"value": "Inner button"}, "backendDOMNodeId": 104}
            ]}),
            &DomIndex::default(),
            &LayoutIndex::default(),
            &Viewport::default(),
            FrameRef {
                kind: FrameKind::Iframe,
                oopif_target_id: None,
                identity: Some(FrameIdentity {
                    frame_id: "inner".into(),
                    loader_id: "loader-inner".into(),
                }),
            },
        );
        document.extend(child);

        let scoped = document.page(0, 300, None, Some(&main_scope(101)));
        assert!(
            scoped
                .selected
                .iter()
                .any(|node| node.name.as_deref() == Some("Inner button")),
            "scoped container lost its same-process iframe content"
        );
        let queried = document.page(0, 300, Some("Inner button"), Some(&main_scope(101)));
        assert_eq!(queried.selected.len(), 1);
        assert_eq!(
            queried.outline,
            "- group \"Container\"\n  - iframe \"Embedded frame\"\n    - button \"Inner button\""
        );
    }

    #[test]
    fn colliding_frame_ids_do_not_cross_scope_or_ancestor_boundaries() {
        let mut document = document_in_frame(
            "main",
            json!({"nodes": [
                {"nodeId": "1", "role": {"value": "group"}, "name": {"value": "Main group"},
                 "backendDOMNodeId": 101, "childIds": ["2"]},
                {"nodeId": "2", "parentId": "1", "role": {"value": "button"},
                 "name": {"value": "Main button"}, "backendDOMNodeId": 102}
            ]}),
        );
        document.extend(document_in_frame(
            "child",
            json!({"nodes": [
                {"nodeId": "1", "role": {"value": "group"}, "name": {"value": "Child group"},
                 "backendDOMNodeId": 201, "childIds": ["2"]},
                {"nodeId": "2", "parentId": "1", "role": {"value": "button"},
                 "name": {"value": "Child button"}, "backendDOMNodeId": 202}
            ]}),
        ));

        let scoped = document.page(0, 300, None, Some(&main_scope(101)));
        let mut names: Vec<_> = scoped
            .selected
            .iter()
            .filter_map(|node| node.name.as_deref())
            .collect();
        names.sort_unstable();
        assert_eq!(names, vec!["Main button", "Main group"]);
        let queried = document.page(0, 300, Some("Main button"), None);
        assert_eq!(
            queried.outline,
            "- group \"Main group\"\n  - button \"Main button\""
        );
    }

    #[test]
    fn scope_root_resolves_in_its_own_target_when_backend_ids_collide() {
        let mut document = document_in_frame(
            "main",
            json!({"nodes": [
                {"nodeId": "1", "role": {"value": "group"}, "name": {"value": "Main group"},
                 "backendDOMNodeId": 101, "childIds": ["2"]},
                {"nodeId": "2", "parentId": "1", "role": {"value": "button"},
                 "name": {"value": "Main button"}, "backendDOMNodeId": 102}
            ]}),
        );
        document.extend(document_in_frame(
            "child",
            json!({"nodes": [
                {"nodeId": "7", "role": {"value": "group"}, "name": {"value": "Child group"},
                 "backendDOMNodeId": 101, "childIds": ["8"]},
                {"nodeId": "8", "parentId": "7", "role": {"value": "button"},
                 "name": {"value": "Child button"}, "backendDOMNodeId": 102}
            ]}),
        ));

        let scope = SemanticScope {
            oopif_target_id: Some("target-child".into()),
            backend_node_id: 101,
        };
        let scoped = document.page(0, 300, None, Some(&scope));
        let mut names: Vec<_> = scoped
            .selected
            .iter()
            .filter_map(|node| node.name.as_deref())
            .collect();
        names.sort_unstable();
        assert_eq!(names, vec!["Child button", "Child group"]);
    }

    #[test]
    fn dangling_parent_does_not_resolve_in_another_frame() {
        let mut document = document_in_frame(
            "main",
            json!({"nodes": [
                {"nodeId": "1", "ignored": true, "role": {"value": "generic"}},
                {"nodeId": "2", "parentId": "1", "role": {"value": "button"},
                 "name": {"value": "Main button"}}
            ]}),
        );
        document.extend(document_in_frame(
            "child",
            json!({"nodes": [
                {"nodeId": "1", "role": {"value": "group"}, "name": {"value": "Unrelated group"}}
            ]}),
        ));
        let page = document.page(0, 300, Some("Main button"), None);
        assert_eq!(page.outline, "- button \"Main button\"");
    }

    #[test]
    fn colliding_frame_parent_ids_cannot_form_an_outline_cycle() {
        let mut document = document_in_frame(
            "main",
            json!({"nodes": [
                {"nodeId": "1", "parentId": "2", "role": {"value": "button"},
                 "name": {"value": "Main button"}},
                {"nodeId": "2", "ignored": true}
            ]}),
        );
        document.extend(document_in_frame(
            "child",
            json!({"nodes": [
                {"nodeId": "2", "parentId": "1", "role": {"value": "button"},
                 "name": {"value": "Child button"}},
                {"nodeId": "1", "ignored": true}
            ]}),
        ));
        let page = document.page(0, 300, None, None);
        assert_eq!(
            page.outline,
            "- button \"Main button\"\n- button \"Child button\""
        );
    }

    #[test]
    fn outline_parent_walk_stops_at_cycles_within_one_frame() {
        for (parents, expected) in [
            (["1", "1"], "- button \"First\"\n  - button \"Second\""),
            (["2", "1"], "  - button \"First\"\n  - button \"Second\""),
        ] {
            let document = document_in_frame(
                "main",
                json!({"nodes": [
                    {"nodeId": "1", "parentId": parents[0], "role": {"value": "button"},
                     "name": {"value": "First"}},
                    {"nodeId": "2", "parentId": parents[1], "role": {"value": "button"},
                     "name": {"value": "Second"}}
                ]}),
            );
            let page = document.page(0, 300, None, None);
            assert_eq!(page.selected.len(), 2);
            assert_eq!(page.outline, expected);
        }
    }

    #[test]
    fn not_rendered_count_propagates_through_extend_and_page() {
        let mut document = SemanticDocument {
            not_rendered_count: 1,
            ..Default::default()
        };
        document.extend(SemanticDocument {
            complete: true,
            ..Default::default()
        });
        assert_eq!(document.page(0, 300, None, None).omissions.not_rendered, 1);
    }

    #[test]
    fn hidden_dom_nodes_do_not_enter_the_visible_working_set() {
        let dom = build_dom_index(&json!({
            "nodeType": 9,
            "children": [
                {"nodeType": 1, "nodeName": "BUTTON", "backendNodeId": 1,
                 "attributes": ["aria-hidden", "true"]},
                {"nodeType": 1, "nodeName": "BUTTON", "backendNodeId": 2,
                 "attributes": ["aria-label", "Reply"]}
            ]
        }));
        let ax = json!({"nodes": [
            {"nodeId": "root", "ignored": false, "role": {"value": "RootWebArea"},
             "childIds": ["retained", "reply"]},
            {"nodeId": "retained", "parentId": "root", "ignored": false,
             "backendDOMNodeId": 1, "role": {"value": "button"},
             "name": {"value": "Retained"}},
            {"nodeId": "reply", "parentId": "root", "ignored": false,
             "backendDOMNodeId": 2, "role": {"value": "button"},
             "name": {"value": "Reply"}}
        ]});
        let document = compose_accessibility_tree(
            &ax,
            &dom,
            &LayoutIndex::default(),
            &Viewport::default(),
            frame(),
        );
        let page = document.page(0, 300, None, None);
        assert_eq!(page.omissions.css_hidden, 1);
        let actionable = page
            .selected
            .iter()
            .filter(|node| !node.actions.is_empty())
            .collect::<Vec<_>>();
        assert_eq!(actionable.len(), 1);
        assert_eq!(actionable[0].name.as_deref(), Some("Reply"));
    }

    #[test]
    fn inline_style_hides_only_on_exact_hiding_declarations() {
        let dom = build_dom_index(&json!({
            "nodeType": 9,
            "children": [
                {"nodeType": 1, "nodeName": "DIV", "backendNodeId": 1,
                 "attributes": ["style", "opacity: 0.98; transition: opacity 0.2s"]},
                {"nodeType": 1, "nodeName": "DIV", "backendNodeId": 2,
                 "attributes": ["style", "--overlay-display:none;opacity:0.5"]},
                {"nodeType": 1, "nodeName": "DIV", "backendNodeId": 3,
                 "attributes": ["style", "color: red; display: none !important"]},
                {"nodeType": 1, "nodeName": "DIV", "backendNodeId": 4,
                 "attributes": ["style", "OPACITY:0"]}
            ]
        }));
        let hidden = |backend| dom.nodes[&backend].css_hidden;
        assert!(!hidden(1));
        assert!(!hidden(2));
        assert!(hidden(3));
        assert!(hidden(4));
        assert_eq!(dom.css_hidden_count, 2);
    }

    #[test]
    fn rendered_layout_overrides_inherited_static_hiding() {
        let dom = build_dom_index(&json!({
            "nodeType": 9,
            "frameId": "F_MAIN",
            "children": [
                {"nodeType": 1, "nodeName": "FORM", "backendNodeId": 1,
                 "attributes": ["style", "visibility: hidden"],
                 "children": [
                    {"nodeType": 1, "nodeName": "INPUT", "backendNodeId": 2,
                     "attributes": ["aria-label", "Business name",
                                    "style", "visibility: visible"]},
                    {"nodeType": 1, "nodeName": "INPUT", "backendNodeId": 3,
                     "attributes": ["aria-label", "Unrendered"]}
                 ]},
                {"nodeType": 1, "nodeName": "DIV", "backendNodeId": 4,
                 "attributes": ["style", "opacity: 0"],
                 "children": [
                    {"nodeType": 1, "nodeName": "SPAN", "children": [
                        {"nodeType": 1, "nodeName": "INPUT", "backendNodeId": 5,
                         "attributes": ["aria-label", "Transparent"]}
                    ]}
                 ]}
            ]
        }));
        let layout = build_layout_index(
            &json!({
                "strings": ["block", "visible", "1", "auto"],
                "documents": [{
                    "nodes": {"backendNodeId": [2, 5]},
                    "layout": {
                        "nodeIndex": [0, 1],
                        "bounds": [[10, 10, 200, 30], [10, 50, 200, 30]],
                        "styles": [[0, 1, 2, 3, 3, 3, 3], [0, 1, 2, 3, 3, 3, 3]],
                        "paintOrders": [1, 2]
                    }
                }]
            }),
            &json!({}),
        );
        let viewport = parse_viewport(&json!({
            "cssVisualViewport": {"pageX": 0.0, "pageY": 0.0,
                                  "clientWidth": 800.0, "clientHeight": 600.0}
        }));
        let document = compose_accessibility_tree(
            &json!({"nodes": [{"nodeId": "root", "ignored": false,
                "role": {"value": "RootWebArea"}, "childIds": []}]}),
            &dom,
            &layout,
            &viewport,
            frame(),
        );
        let page = document.page(0, 300, None, None);
        let names = page
            .selected
            .iter()
            .filter_map(|node| Some((node.name.as_deref()?, node.visibility)))
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            vec![("Business name", BrowserVisibility::InViewport)]
        );
    }

    #[test]
    fn dom_supplement_adds_only_explicit_visible_custom_actions() {
        let dom = build_dom_index(&json!({
            "nodeType": 9,
            "frameId": "F_MAIN",
            "children": [
                {"nodeType": 1, "nodeName": "DIV", "backendNodeId": 1,
                 "attributes": ["aria-label", "Custom action", "onclick", "run()"]},
                {"nodeType": 1, "nodeName": "DIV", "backendNodeId": 2,
                 "attributes": ["aria-label", "Static panel"]}
            ]
        }));
        let layout = build_layout_index(
            &json!({
                "strings": ["block", "visible", "1", "auto"],
                "documents": [{
                    "nodes": {"backendNodeId": [1, 2]},
                    "layout": {
                        "nodeIndex": [0, 1],
                        "bounds": [[10, 10, 100, 30], [10, 50, 100, 30]],
                        "styles": [[0, 1, 2, 3, 3, 3, 3], [0, 1, 2, 3, 3, 3, 3]],
                        "paintOrders": [1, 2]
                    }
                }]
            }),
            &json!({}),
        );
        let viewport = parse_viewport(&json!({
            "cssVisualViewport": {"pageX": 0.0, "pageY": 0.0,
                                  "clientWidth": 800.0, "clientHeight": 600.0}
        }));
        let document = compose_accessibility_tree(
            &json!({"nodes": [{"nodeId": "root", "ignored": false,
                "role": {"value": "RootWebArea"}, "childIds": []}]}),
            &dom,
            &layout,
            &viewport,
            frame(),
        );
        let page = document.page(0, 300, None, None);
        assert!(page.selected.iter().any(|node| {
            node.name.as_deref() == Some("Custom action")
                && node.actions == vec![BrowserActionKind::Click, BrowserActionKind::Pointer]
        }));
        assert!(page
            .selected
            .iter()
            .all(|node| node.name.as_deref() != Some("Static panel")));
    }

    #[test]
    fn dom_supplement_exposes_scrollable_containers_without_click_authority() {
        let dom = build_dom_index(&json!({
            "nodeType": 9,
            "frameId": "F_MAIN",
            "children": [
                {"nodeType": 1, "nodeName": "DIV", "backendNodeId": 1,
                 "attributes": ["aria-label", "Scrollable archive"]},
                {"nodeType": 1, "nodeName": "DIV", "backendNodeId": 2,
                 "attributes": ["aria-label", "Overflow-visible panel"]}
            ]
        }));
        let layout = build_layout_index(
            &json!({
                "strings": ["block", "visible", "1", "auto", "default", "static", "0", "scroll"],
                "documents": [{
                    "nodes": {"backendNodeId": [1, 2]},
                    "layout": {
                        "nodeIndex": [0, 1],
                        "bounds": [[10, 10, 100, 50], [10, 80, 100, 50]],
                        "clientRects": [[10, 10, 100, 50], [10, 80, 100, 50]],
                        "scrollRects": [[0, 0, 100, 250], [0, 0, 100, 250]],
                        "styles": [
                            [0, 1, 2, 3, 4, 5, 6, 3, 7],
                            [0, 1, 2, 3, 4, 5, 6, 1, 1]
                        ],
                        "paintOrders": [1, 2]
                    }
                }]
            }),
            &json!({}),
        );
        let viewport = parse_viewport(&json!({
            "cssVisualViewport": {"pageX": 0.0, "pageY": 0.0,
                                  "clientWidth": 800.0, "clientHeight": 600.0}
        }));
        let document = compose_accessibility_tree(
            &json!({"nodes": [{"nodeId": "root", "ignored": false,
                "role": {"value": "RootWebArea"}, "childIds": []}]}),
            &dom,
            &layout,
            &viewport,
            frame(),
        );
        let page = document.page(0, 300, None, None);
        let scrollable = page
            .selected
            .iter()
            .find(|node| node.name.as_deref() == Some("Scrollable archive"))
            .expect("scrollable DOM supplement");
        assert_eq!(scrollable.actions, vec![BrowserActionKind::Scroll]);
        assert!(page
            .selected
            .iter()
            .all(|node| node.name.as_deref() != Some("Overflow-visible panel")));
    }

    #[test]
    fn layout_ranks_in_viewport_actions_before_offscreen_content() {
        let dom = build_dom_index(&json!({
            "nodeType": 9,
            "children": [
                {"nodeType": 1, "nodeName": "P", "backendNodeId": 1},
                {"nodeType": 1, "nodeName": "BUTTON", "backendNodeId": 2}
            ]
        }));
        let layout = build_layout_index(
            &json!({
                "strings": ["block", "visible", "1", "auto", "pointer"],
                "documents": [{
                    "nodes": {"backendNodeId": [1, 2]},
                    "layout": {
                        "nodeIndex": [0, 1],
                        "bounds": [[0, 5000, 100, 20], [10, 10, 100, 30]],
                        "styles": [[0, 1, 2, 3, 4], [0, 1, 2, 3, 4]],
                        "paintOrders": [1, 2]
                    }
                }]
            }),
            &json!({}),
        );
        let viewport = parse_viewport(&json!({
            "cssVisualViewport": {"pageX": 0.0, "pageY": 0.0,
                                  "clientWidth": 800.0, "clientHeight": 600.0}
        }));
        let ax = json!({"nodes": [
            {"nodeId": "root", "ignored": false, "role": {"value": "RootWebArea"},
             "childIds": ["text", "reply"]},
            {"nodeId": "text", "parentId": "root", "ignored": false,
             "backendDOMNodeId": 1, "role": {"value": "StaticText"},
             "name": {"value": "Old content"}},
            {"nodeId": "reply", "parentId": "root", "ignored": false,
             "backendDOMNodeId": 2, "role": {"value": "button"},
             "name": {"value": "Reply"}}
        ]});
        let document = compose_accessibility_tree(&ax, &dom, &layout, &viewport, frame());
        let page = document.page(0, 1, None, None);
        assert_eq!(page.selected[0].name.as_deref(), Some("Reply"));
        assert_eq!(page.next_offset, Some(1));
    }

    #[test]
    fn page_occlusion_tests_each_control_against_the_boxes_that_can_cover_it() {
        let mut dom = DomIndex::default();
        let mut layout = LayoutIndex::default();
        let positioned = |position: &str, extra: &[(&str, &str)]| {
            let mut styles = HashMap::from([("position".to_owned(), position.to_owned())]);
            styles.extend(
                extra
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), (*v).to_owned())),
            );
            styles
        };
        let mut add = |backend: i64, parent: Option<i64>, bounds: Rect, paint: i64, styles| {
            dom.nodes.insert(
                backend,
                DomMeta {
                    parent_backend_node_id: parent,
                    ..Default::default()
                },
            );
            layout.nodes.insert(
                backend,
                LayoutMeta {
                    bounds: Some(bounds),
                    paint_order: Some(paint),
                    styles,
                    ..Default::default()
                },
            );
        };
        let rect = |x: f64, y: f64, width: f64, height: f64| Rect {
            x,
            y,
            width,
            height,
        };
        // A deep page of static boxes painted above every control: none can cover one.
        for backend in 1..=4096 {
            let parent = (backend % 32 != 1).then_some(backend - 1);
            add(
                backend,
                parent,
                rect(0.0, 0.0, 800.0, 2000.0),
                2,
                positioned("static", &[]),
            );
        }
        // A fixed header over the first controls; a fixed box that lets the pointer through; an absolute box over one
        // control further down; and an absolute box around the last control that is its own ancestor.
        add(
            20_000,
            None,
            rect(0.0, 0.0, 800.0, 300.0),
            9,
            positioned("fixed", &[]),
        );
        add(
            20_002,
            None,
            rect(0.0, 400.0, 800.0, 10.0),
            9,
            positioned("absolute", &[]),
        );
        add(
            20_001,
            None,
            rect(0.0, 0.0, 800.0, 2000.0),
            9,
            positioned("fixed", &[("pointer-events", "none")]),
        );
        add(
            30_000,
            None,
            rect(0.0, 640.0, 800.0, 10.0),
            9,
            positioned("absolute", &[]),
        );
        let mut nodes = Vec::new();
        for i in 1..=64_i64 {
            let backend = 10_000 + i;
            let parent = if i == 64 { 30_000 } else { 4096 };
            add(
                backend,
                Some(parent),
                rect(0.0, (i * 10) as f64, 100.0, 8.0),
                1,
                positioned("static", &[]),
            );
            nodes.push(SemanticNode {
                ax_id: backend.to_string(),
                parent_ax_id: None,
                child_ax_ids: Vec::new(),
                backend_node_id: Some(backend),
                role: "button".to_owned(),
                name: Some(format!("Control {i}")),
                value: None,
                states: BTreeMap::new(),
                frame: frame(),
                visibility: BrowserVisibility::InViewport,
                actions: vec![BrowserActionKind::Click],
                document_order: i as usize,
            });
        }
        apply_page_occlusion(&mut nodes, &dom, &layout);
        for (i, node) in (1..=64_i64).zip(&nodes) {
            // Wholly under the header (its top at i * 10, its bottom 8 below, the header ending at 300), or under the
            // absolute box at 400.
            let covered = i * 10 + 8 <= 300 || i == 40;
            let expected = if covered {
                BrowserVisibility::PageOccluded
            } else {
                BrowserVisibility::InViewport
            };
            assert_eq!(node.visibility, expected, "control {i}");
        }
    }

    /// `apply_page_occlusion` as it was before overlays were collected once: kept here, unchanged, to prove the
    /// faster pass marks every node the same.
    fn apply_page_occlusion_before(
        nodes: &mut [SemanticNode],
        dom: &DomIndex,
        layout: &LayoutIndex,
    ) {
        for node in nodes {
            if node.visibility != BrowserVisibility::InViewport {
                continue;
            }
            let Some(target_backend) = node.backend_node_id else {
                continue;
            };
            let Some(target) = layout.nodes.get(&target_backend) else {
                continue;
            };
            let (Some(target_bounds), Some(target_paint)) = (target.bounds, target.paint_order)
            else {
                continue;
            };
            let covered = layout.nodes.iter().any(|(&backend, overlay)| {
                if backend == target_backend
                    || dom.shares_dom_branch(backend, target_backend)
                    || overlay
                        .paint_order
                        .is_none_or(|paint| paint <= target_paint)
                    || !overlay
                        .styles
                        .get("position")
                        .is_some_and(|position| matches!(position.as_str(), "fixed" | "absolute"))
                    || overlay
                        .styles
                        .get("pointer-events")
                        .is_some_and(|value| value == "none")
                    || layout_hidden(overlay)
                {
                    return false;
                }
                overlay
                    .bounds
                    .is_some_and(|bounds| bounds.has_area() && bounds.covers(target_bounds))
            });
            if covered {
                node.visibility = BrowserVisibility::PageOccluded;
            }
        }
    }

    #[test]
    fn page_occlusion_marks_every_node_as_before_overlays_were_collected_once() {
        // A small deterministic generator (xorshift64*), so every run checks the same pages.
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = move |below: u64| {
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            state.wrapping_mul(0x2545_F491_4F6C_DD1D) % below
        };
        let positions = ["static", "relative", "fixed", "absolute", "sticky"];
        let hiding = [
            None,
            Some(("display", "none")),
            Some(("visibility", "hidden")),
            Some(("opacity", "0")),
            Some(("opacity", "0.5")),
        ];
        let visibilities = [
            BrowserVisibility::InViewport,
            BrowserVisibility::InViewport,
            BrowserVisibility::InViewport,
            BrowserVisibility::NearViewport,
            BrowserVisibility::Offscreen,
        ];
        let mut occluded = 0;
        for page in 0..2_000 {
            let count = 1 + next(48) as i64;
            let mut dom = DomIndex::default();
            let mut layout = LayoutIndex::default();
            for backend in 1..=count {
                // Parents come first, so the DOM is a forest; a few nodes have no DOM entry at all.
                let parent =
                    (backend > 1 && next(4) != 0).then(|| 1 + next(backend as u64 - 1) as i64);
                if next(16) != 0 {
                    dom.nodes.insert(
                        backend,
                        DomMeta {
                            parent_backend_node_id: parent,
                            ..Default::default()
                        },
                    );
                }
                if next(8) == 0 {
                    continue; // no layout
                }
                let mut styles = HashMap::new();
                styles.insert(
                    "position".to_owned(),
                    positions[next(positions.len() as u64) as usize].to_owned(),
                );
                if next(4) == 0 {
                    let value = if next(2) == 0 { "none" } else { "auto" };
                    styles.insert("pointer-events".to_owned(), value.to_owned());
                }
                if let Some((property, value)) = hiding[next(hiding.len() as u64) as usize] {
                    styles.insert(property.to_owned(), value.to_owned());
                }
                // Coordinates on a coarse grid, so that boxes often cover, touch or match one another exactly.
                let bounds = if next(10) == 0 {
                    None
                } else {
                    let [x, y, width, height] = [8, 8, 6, 6].map(|n| (next(n) * 50) as f64);
                    Some(Rect {
                        x,
                        y,
                        width,
                        height,
                    })
                };
                layout.nodes.insert(
                    backend,
                    LayoutMeta {
                        bounds,
                        paint_order: (next(10) != 0).then(|| next(6) as i64),
                        styles,
                        ..Default::default()
                    },
                );
            }
            let nodes = (1..=count + 2)
                .map(|backend| SemanticNode {
                    ax_id: format!("{page}:{backend}"),
                    parent_ax_id: None,
                    child_ax_ids: Vec::new(),
                    // Two nodes past the page, and some with no backend node, have no layout to test.
                    backend_node_id: (next(12) != 0).then_some(backend),
                    role: "button".to_owned(),
                    name: None,
                    value: None,
                    states: BTreeMap::new(),
                    frame: frame(),
                    visibility: visibilities[next(visibilities.len() as u64) as usize],
                    actions: vec![BrowserActionKind::Click],
                    document_order: backend as usize,
                })
                .collect::<Vec<_>>();
            let mut before = nodes.clone();
            let mut after = nodes;
            apply_page_occlusion_before(&mut before, &dom, &layout);
            apply_page_occlusion(&mut after, &dom, &layout);
            for (old, new) in before.iter().zip(&after) {
                assert_eq!(
                    old.visibility, new.visibility,
                    "page {page}, node {}",
                    old.ax_id
                );
            }
            occluded += after
                .iter()
                .filter(|node| node.visibility == BrowserVisibility::PageOccluded)
                .count();
        }
        // The pages must exercise occlusion, not only pass through it.
        assert!(occluded > 300, "only {occluded} nodes occluded");
    }

    #[test]
    fn fixed_painted_overlay_marks_covered_action_as_page_occluded() {
        let dom = build_dom_index(&json!({
            "nodeType": 9,
            "frameId": "F_MAIN",
            "children": [
                {"nodeType": 1, "nodeName": "BUTTON", "backendNodeId": 1},
                {"nodeType": 1, "nodeName": "DIV", "backendNodeId": 2}
            ]
        }));
        let layout = build_layout_index(
            &json!({
                "strings": ["block", "visible", "1", "auto", "fixed", "100"],
                "documents": [{
                    "nodes": {"backendNodeId": [1, 2]},
                    "layout": {
                        "nodeIndex": [0, 1],
                        "bounds": [[10, 10, 100, 30], [0, 0, 800, 600]],
                        "styles": [[0, 1, 2, 3, 3, 3, 3], [0, 1, 2, 3, 3, 4, 5]],
                        "paintOrders": [1, 2]
                    }
                }]
            }),
            &json!({}),
        );
        let viewport = parse_viewport(&json!({
            "cssVisualViewport": {"pageX": 0.0, "pageY": 0.0,
                                  "clientWidth": 800.0, "clientHeight": 600.0}
        }));
        let ax = json!({"nodes": [
            {"nodeId": "root", "ignored": false, "role": {"value": "RootWebArea"},
             "childIds": ["button"]},
            {"nodeId": "button", "parentId": "root", "ignored": false,
             "backendDOMNodeId": 1, "role": {"value": "button"},
             "name": {"value": "Covered"}}
        ]});
        let document = compose_accessibility_tree(&ax, &dom, &layout, &viewport, frame());
        let page = document.page(0, 300, None, None);
        assert!(page
            .selected
            .iter()
            .all(|node| node.name.as_deref() != Some("Covered")));
        assert_eq!(page.omissions.page_occluded, 1);
    }

    #[test]
    fn dialog_container_does_not_occlude_its_own_actions() {
        let dom = build_dom_index(&json!({
            "nodeType": 9,
            "frameId": "F_MAIN",
            "children": [{
                "nodeType": 1,
                "nodeName": "DIV",
                "backendNodeId": 10,
                "attributes": ["role", "alertdialog", "aria-label", "Remove app"],
                "children": [
                    {"nodeType": 1, "nodeName": "BUTTON", "backendNodeId": 11,
                     "attributes": ["aria-label", "Cancel"]},
                    {"nodeType": 1, "nodeName": "BUTTON", "backendNodeId": 12,
                     "attributes": ["aria-label", "Remove"]}
                ]
            }]
        }));
        let layout = build_layout_index(
            &json!({
                "strings": ["block", "visible", "1", "auto", "default", "static", "0", "fixed", "100"],
                "documents": [{
                    "nodes": {"backendNodeId": [10, 11, 12]},
                    "layout": {
                        "nodeIndex": [0, 1, 2],
                        "bounds": [[0, 0, 800, 600], [250, 400, 120, 36], [390, 400, 120, 36]],
                        "styles": [
                            [0, 1, 2, 3, 4, 7, 8, 3, 3],
                            [0, 1, 2, 3, 4, 5, 6, 3, 3],
                            [0, 1, 2, 3, 4, 5, 6, 3, 3]
                        ],
                        "paintOrders": [100, 10, 11]
                    }
                }]
            }),
            &json!({}),
        );
        let viewport = parse_viewport(&json!({
            "cssVisualViewport": {"pageX": 0.0, "pageY": 0.0,
                                  "clientWidth": 800.0, "clientHeight": 600.0}
        }));
        let ax = json!({"nodes": [
            {"nodeId": "root", "ignored": false, "role": {"value": "RootWebArea"},
             "childIds": ["dialog"]},
            {"nodeId": "dialog", "parentId": "root", "ignored": false,
             "backendDOMNodeId": 10, "role": {"value": "alertdialog"},
             "name": {"value": "Remove app"}, "childIds": ["cancel", "remove"]},
            {"nodeId": "cancel", "parentId": "dialog", "ignored": false,
             "backendDOMNodeId": 11, "role": {"value": "button"},
             "name": {"value": "Cancel"}, "childIds": []},
            {"nodeId": "remove", "parentId": "dialog", "ignored": false,
             "backendDOMNodeId": 12, "role": {"value": "button"},
             "name": {"value": "Remove"}, "childIds": []}
        ]});
        let document = compose_accessibility_tree(&ax, &dom, &layout, &viewport, frame());
        let page = document.page(0, 300, None, None);
        let actions = page
            .selected
            .iter()
            .filter(|node| !node.actions.is_empty())
            .filter_map(|node| node.name.as_deref())
            .collect::<Vec<_>>();
        assert_eq!(actions, vec!["Cancel", "Remove"]);
        assert_eq!(page.omissions.page_occluded, 0);
    }

    #[test]
    fn semantic_text_removes_icon_glyphs_and_nonbreaking_spaces() {
        assert_eq!(
            clean_semantic_text("\u{e001} Reply\u{00a0}now \u{f8ff}".to_owned()).as_deref(),
            Some("Reply now")
        );
    }
}
