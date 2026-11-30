// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Response shaping for `get_window_state`, shared by every platform backend.
//!
//! A backend walks its accessibility API and builds the complete legacy
//! payload (structured `elements`, `tree_markdown`, a text block with the same
//! markdown, plus metadata). [`apply`] then reduces that payload to what a
//! model needs:
//!
//! * ONE tree representation (`tree_format`, default compact markdown),
//! * trimmed metadata (`_note`, `background_input`) unless `verbose`,
//! * a stated truncation line when the walk hit the `max_elements` budget,
//! * with `since: <snapshot_id>`, only the rows that changed against that
//!   snapshot, falling back to a full read when the snapshot is unknown or
//!   retired. The rows a diff compares against are kept on the snapshot in
//!   the platform's [`crate::snapshot_store`], so they retire with its tokens.
//!
//! `full_output: true` restores the full tree and structured payload (both
//! representations, all metadata, the platform walk caps), with snapshot identity
//! also available in the text header.
//!
//! The diff works on the rendered markdown rows, which every backend emits in
//! the same `- [N] Role "label" ...` shape, so it also sees display-only rows
//! (static text) that the structured `elements` array omits.

use crate::element_token::{format_snapshot_id, parse_snapshot_handle};
use crate::protocol::{Content, ToolResult};
use crate::snapshot_store::{SinceBase, SnapshotRows};
use crate::walk_defaults::{WalkDefaults, WalkLimits};
use serde_json::{json, Value};

/// Default accessibility-node budget for a model-facing read. The platform
/// walkers default to 2 000 (macOS) or 5 000 (Windows, Linux) nodes, which
/// renders 40-100K characters for an ordinary window.
pub const DEFAULT_MAX_ELEMENTS: usize = 250;

/// Largest old-rows x new-rows product the line diff will compute.
const DIFF_CELL_LIMIT: usize = 6_000_000;
/// A diff larger than this share (percent) of the full markdown is not worth
/// it: return the full read instead.
const DIFF_MAX_PERCENT_OF_FULL: usize = 60;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TreeFormat {
    /// Compact markdown only (default).
    Markdown,
    /// Structured `elements` only.
    Elements,
    /// Both, as before this change.
    Both,
}

impl TreeFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            TreeFormat::Markdown => "markdown",
            TreeFormat::Elements => "elements",
            TreeFormat::Both => "both",
        }
    }
}

/// Caller-controlled shape of the response.
#[derive(Clone, Debug)]
pub struct ViewOptions {
    pub tree_format: TreeFormat,
    pub verbose: bool,
    pub full_output: bool,
    pub since: Option<String>,
    /// False for a screenshot-only read (`include_accessibility_tree:false`).
    pub tree_read: bool,
}

/// JSON schema fragments for the shared arguments, so every backend declares
/// the same properties.
pub fn schema_properties() -> Value {
    json!({
        "tree_format": {
            "type": "string",
            "enum": ["markdown", "elements", "both"],
            "description": "Which tree representation to return. Default \"markdown\": the compact `tree_markdown` only, where a row `[N]` is addressed with element_token `<snapshot_id>:N`. \"elements\": the structured `elements` array only (per-element element_token, frame, parent_index, value), plus `observations`: display-only rows such as static text, with role, label, value and frame but no element_token, for reading and verify_state only. \"both\": the two together, as before; roughly doubles the size."
        },
        "since": {
            "type": "string",
            "description": "A `snapshot_id` from an earlier get_window_state of the same window, or \"latest\" for this window's most recent read with the same query/max_elements/max_depth. Use it on every re-read after acting. Returns only what changed against that snapshot: `+` added rows, `~` changed rows, `-` removed rows (removed ids are the old snapshot's), or `no change`. Falls back to a full read when the snapshot is unknown, retired (a later read of the window replaced it, or its session ended), belongs to another window, or was read with a different query/max_elements/max_depth; `since_status` says which. The response still carries a NEW snapshot_id and its element_tokens; rows not listed keep their previous [N] unless a `reindexed:` line says otherwise. Every tree read also returns the window's `ui_tree_revision`: it stays the same while reads of the same view see the same rows, and grows when they change. Pass it as `ui_tree_revision` on an action to have the action refused with `stale_revision`, before any input, when a later read saw the tree change."
        },
        "verbose": {
            "type": "boolean",
            "description": "Default false. Set true to include the `_note` string and the full `background_input` capability report (macOS), which are omitted by default to save context."
        },
        "full_output": {
            "type": "boolean",
            "description": "Default false. Set true to restore the previous full response: both `elements` and `tree_markdown`, all metadata, and the platform's own walk limits unless max_elements / max_depth are passed. Does not combine with `since`."
        },
        "display_only": {
            "type": "boolean",
            "description": DISPLAY_ONLY_DESCRIPTION
        }
    })
}

// `display_only` is a public, side-effect-free capture for live previews
// (picture-in-picture) that poll a window several times a second. It maps
// onto each backend's internal observation-only read: no snapshot is
// published, refreshed or removed, and no action capture is registered, so
// the agent's element tokens and pixel frame for the window stay valid.
//
// Hosts detect it by the property in `get_window_state`'s input schema
// (T3 Code checks `"display_only" in input_schema.properties`), so the
// description, refusal and response fields match T3 Code's Linux patch
// word for word.
const DISPLAY_ONLY_DESCRIPTION: &str = "Default false. With include_accessibility_tree:false, returns pixels for display without registering an action capture or replacing the agent snapshot. The image cannot ground input actions.";

/// Refusal when `display_only` is asked for together with a tree walk.
pub const DISPLAY_ONLY_NEEDS_NO_TREE: &str =
    "display_only requires include_accessibility_tree:false";

/// `frame_note` on a display-only response.
pub const DISPLAY_ONLY_FRAME_NOTE: &str = "Display-only preview; not registered for input actions. Obtain a normal get_window_state screenshot before acting.";

/// Read `display_only`. A display-only read must skip the tree walk, because
/// a walk is what produces element rows and tokens.
pub fn display_only(args: &Value) -> Result<bool, ToolResult> {
    if args.get("display_only").and_then(Value::as_bool) != Some(true) {
        return Ok(false);
    }
    if args
        .get("include_accessibility_tree")
        .and_then(Value::as_bool)
        != Some(false)
    {
        return Err(ToolResult::error(DISPLAY_ONLY_NEEDS_NO_TREE));
    }
    Ok(true)
}

/// Mark a display-only response.
pub fn mark_display_only(structured: &mut Value) {
    structured["display_only"] = json!(true);
    structured["frame_note"] = json!(DISPLAY_ONLY_FRAME_NOTE);
}

/// Add the shared `tree_format` / `since` / `verbose` / `full_output` / `display_only`
/// properties to a backend's `get_window_state` input schema.
pub fn extend_input_schema(mut schema: Value) -> Value {
    if let (Some(props), Some(extra)) = (
        schema.get_mut("properties").and_then(Value::as_object_mut),
        schema_properties().as_object().cloned(),
    ) {
        props.extend(extra);
    }
    schema
}

impl ViewOptions {
    pub fn from_args(args: &Value) -> Result<Self, ToolResult> {
        let full_output = args.get("full_output").and_then(Value::as_bool) == Some(true);
        let tree_format = match args.get("tree_format") {
            None | Some(Value::Null) => {
                if full_output {
                    TreeFormat::Both
                } else {
                    TreeFormat::Markdown
                }
            }
            Some(Value::String(s)) => match s.as_str() {
                "markdown" => TreeFormat::Markdown,
                "elements" => TreeFormat::Elements,
                "both" => TreeFormat::Both,
                other => {
                    return Err(ToolResult::error(format!(
                        "tree_format must be one of \"markdown\", \"elements\", \"both\"; got \"{other}\"."
                    )))
                }
            },
            Some(_) => {
                return Err(ToolResult::error(
                    "tree_format must be one of \"markdown\", \"elements\", \"both\".",
                ))
            }
        };
        let since = match args.get("since") {
            None | Some(Value::Null) => None,
            // Models sometimes spell "no baseline" as the string "null".
            Some(Value::String(s))
                if matches!(s.trim().to_ascii_lowercase().as_str(), "" | "null" | "none") =>
            {
                None
            }
            Some(Value::String(s)) => Some(s.trim().to_owned()),
            Some(_) => {
                return Err(ToolResult::error(
                    "since must be a snapshot_id string from an earlier get_window_state.",
                ))
            }
        };
        Ok(Self {
            tree_format,
            verbose: args.get("verbose").and_then(Value::as_bool) == Some(true),
            full_output,
            since: if full_output { None } else { since },
            tree_read: args
                .get("include_accessibility_tree")
                .and_then(Value::as_bool)
                != Some(false),
        })
    }

    /// Node budget for the walk. An explicit `max_elements` always wins;
    /// otherwise a plain model-facing read gets the saved
    /// `get_window_state.max_elements` default, or [`DEFAULT_MAX_ELEMENTS`]
    /// when none is saved, while `full_output` and internal observation reads
    /// keep the platform cap.
    ///
    /// A `query` read filters the walked rows afterwards, so a small node
    /// budget would hide matches that sit past it (an Electron form field
    /// after a long list read back as zero matches). The filter already keeps
    /// the response small, so a query searches with at least the platform
    /// cap.
    pub fn max_elements(
        &self,
        args: &Value,
        limits: WalkLimits,
        saved: WalkDefaults,
        observation_only: bool,
    ) -> usize {
        let has_query = has_query(args);
        if let Some(n) = args.get("max_elements").and_then(Value::as_u64) {
            let n = n.max(1) as usize;
            return if has_query {
                n.max(limits.max_elements)
            } else {
                n
            };
        }
        if has_query || self.full_output || observation_only {
            return limits.max_elements;
        }
        saved
            .max_elements
            .unwrap_or(DEFAULT_MAX_ELEMENTS.min(limits.max_elements))
    }

    /// Depth cap for the walk, `None` for no cap. An explicit `max_depth`
    /// always wins; otherwise a plain model-facing read gets the saved
    /// `get_window_state.max_depth` default, and every other read the
    /// platform cap. A saved depth never narrows a `query` read, for the same
    /// reason as [`ViewOptions::max_elements`].
    pub fn max_depth(
        &self,
        args: &Value,
        limits: WalkLimits,
        saved: WalkDefaults,
        observation_only: bool,
    ) -> Option<usize> {
        if let Some(n) = args.get("max_depth").and_then(Value::as_u64) {
            return Some(n.max(1) as usize);
        }
        if has_query(args) || self.full_output || observation_only {
            return limits.max_depth;
        }
        saved.max_depth.or(limits.max_depth)
    }
}

fn has_query(args: &Value) -> bool {
    args.get("query")
        .and_then(Value::as_str)
        .is_some_and(|q| !q.trim().is_empty())
}

/// What a `since` read resolved to.
#[derive(Clone, Debug, PartialEq, Eq)]
enum SinceOutcome {
    Diff(DiffReport),
    Fallback(&'static str),
}

/// Inputs that identify the view a snapshot was read with. A diff is only
/// meaningful between two reads of the same view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewKey {
    pub query: Option<String>,
    pub max_elements: usize,
    pub max_depth: Option<usize>,
}

/// The rows one read rendered, kept on its snapshot as a later diff's base.
#[derive(Debug)]
pub struct ReadRows {
    pub key: ViewKey,
    pub markdown: String,
}

pub struct ViewContext<'a> {
    pub pid: i64,
    pub window_id: u64,
    pub key: ViewKey,
    /// The platform's snapshot store, which keeps each read's rows.
    pub snapshots: &'a dyn SnapshotRows,
    /// Describes the focused element, called only for a `no change` answer.
    pub focus_probe: Option<&'a dyn Fn() -> Option<String>>,
}

/// Shape a finished `get_window_state` payload in place.
pub fn apply(
    opts: &ViewOptions,
    ctx: &ViewContext<'_>,
    content: &mut [Content],
    structured: &mut Value,
) {
    // A tree read records its rows, none included, for the window's
    // ui_tree_revision. A screenshot-only read leaves the revision alone.
    let revision = structured
        .get("tree_markdown")
        .and_then(Value::as_str)
        .filter(|_| opts.tree_read)
        .map(|md| {
            crate::ui_tree_revision::record(
                ctx.pid,
                ctx.window_id,
                &ctx.key,
                structured.get("snapshot_id").and_then(Value::as_str),
                md,
            )
        });
    if let Some(revision) = revision {
        structured[crate::ui_tree_revision::UI_TREE_REVISION_ARG] = json!(revision);
    }
    // Publish identity even for full_output and empty trees. It comes from the
    // completed structured result, never a guessed or not-yet-published id.
    let sid = structured.get("snapshot_id").and_then(Value::as_str);
    if sid.is_some() || revision.is_some() {
        let mut identity = String::new();
        if let Some(sid) = sid {
            identity.push_str(&format!(" snapshot_id={sid}"));
        }
        if let Some(revision) = revision {
            identity.push_str(&format!(" ui_tree_revision={revision}"));
        }
        for part in content.iter_mut() {
            if let Content::Text { text, .. } = part {
                if text.starts_with("window_id=") {
                    let end = text.find('\n').unwrap_or(text.len());
                    text.insert_str(end, &identity);
                    break;
                }
            }
        }
    }
    let no_match = structured
        .get("tree_markdown")
        .and_then(Value::as_str)
        .and_then(|md| no_match_line(&ctx.key, md, structured));
    if let Some(line) = &no_match {
        append_to_tree_block(content, line);
    }
    if opts.full_output {
        return;
    }
    trim_metadata(opts, structured);
    let Some(md) = structured
        .get("tree_markdown")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        drop_walk_diagnostics(opts, structured);
        return;
    };
    let snapshot_id = structured
        .get("snapshot_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let current = snapshot_id.as_deref().and_then(parse_snapshot_handle);

    // `since:"latest"` names this window's most recent read of the same view.
    let since_resolved = opts.since.as_deref().map(|since| {
        if since.eq_ignore_ascii_case(SINCE_LATEST) {
            current
                .and_then(|current| {
                    ctx.snapshots
                        .latest_read(current, ctx.pid as i32, ctx.window_id, &ctx.key)
                })
                .map(format_snapshot_id)
                .unwrap_or_default()
        } else {
            since.to_owned()
        }
    });
    let outcome = since_resolved.as_deref().map(|since| {
        if since.is_empty() {
            SinceOutcome::Fallback("no_baseline")
        } else {
            resolve_since(since, current, &md, ctx)
        }
    });
    if let Some(current) = current {
        ctx.snapshots.keep_rows(
            current,
            ReadRows {
                key: ctx.key.clone(),
                markdown: md.clone(),
            },
        );
    }

    // Header text added to the first line of the tree block.
    let mut header_extra = String::new();
    let truncation = truncation_line(structured, &ctx.key);
    if let Some(line) = &truncation {
        structured["truncation_hint"] = json!(line);
    }

    let body;
    match outcome {
        Some(SinceOutcome::Diff(report)) => {
            let since = since_resolved.as_deref().unwrap_or_default();
            let focus = if report.is_empty() {
                ctx.focus_probe.and_then(|probe| probe())
            } else {
                None
            };
            let text = report.render(since, snapshot_id.as_deref(), focus.as_deref());
            structured["since"] = json!(since);
            structured["since_status"] = json!(if report.is_empty() {
                "no_change"
            } else {
                "diff"
            });
            structured["tree_diff"] = json!(text);
            structured["diff_counts"] = json!({
                "added": report.added.len(),
                "changed": report.changed.len(),
                "removed": report.removed.len(),
            });
            if let Some(focus) = focus {
                structured["focused_element"] = json!(focus);
            }
            let keep: std::collections::HashSet<u64> = report
                .added
                .iter()
                .chain(report.changed.iter())
                .filter_map(|row| row.index)
                .collect();
            retain_elements(structured, opts.tree_format, Some(&keep));
            if let Some(obj) = structured.as_object_mut() {
                obj.remove("tree_markdown");
            }
            if structured.get("truncated").and_then(Value::as_bool) == Some(true) {
                if let (Some(sid), Some(last)) = (
                    &snapshot_id,
                    parse_rows(&md).iter().filter_map(|row| row.index).max(),
                ) {
                    header_extra.push_str(&format!(
                        "\nthis read stops at row [{last}]: rows past it from a larger read are not in {sid}"
                    ));
                }
            }
            body = text;
        }
        other => {
            if let Some(SinceOutcome::Fallback(reason)) = &other {
                let since = opts.since.as_deref().unwrap_or_default();
                let since = match since_resolved.as_deref() {
                    Some(resolved) if !resolved.is_empty() => resolved,
                    _ => since,
                };
                structured["since"] = json!(since);
                structured["since_status"] = json!(reason);
                header_extra.push_str(&format!(
                    "\nsince={since}: {}; full read follows.",
                    fallback_text(reason)
                ));
            }
            match opts.tree_format {
                TreeFormat::Markdown => {
                    body = md.clone();
                    retain_elements(structured, TreeFormat::Markdown, None);
                }
                TreeFormat::Elements => {
                    body = "(tree is in structuredContent.elements; pass tree_format \"markdown\" for the compact text rendering)".to_owned();
                    if let Some(obj) = structured.as_object_mut() {
                        obj.remove("tree_markdown");
                    }
                }
                TreeFormat::Both => {
                    body = md.clone();
                }
            }
            if let (TreeFormat::Markdown, Some(sid)) = (opts.tree_format, &snapshot_id) {
                let truncated = structured.get("truncated").and_then(Value::as_bool) == Some(true);
                header_extra.push_str(&token_hint(sid, &md, truncated));
            }
        }
    }
    structured["tree_format"] = json!(opts.tree_format.as_str());

    if let Some(line) = truncation {
        // Backends that already print the long PARTIAL TREE note keep it.
        let already_noted = content.iter().any(|c| match c {
            Content::Text { text, .. } => text.contains("PARTIAL TREE"),
            _ => false,
        });
        if !already_noted {
            header_extra.push('\n');
            header_extra.push_str(&line);
        }
    }

    rewrite_tree_block(content, &md, &header_extra, &body);
    drop_walk_diagnostics(opts, structured);
}

/// A `query` that matched no row would otherwise return a bare header over an
/// empty tree, which callers read as a failed walk and retry unchanged.
fn no_match_line(key: &ViewKey, md: &str, structured: &Value) -> Option<String> {
    let query = key.query.as_deref().filter(|q| !q.trim().is_empty())?;
    if crate::element_query::matching_rows(md, query) > 0 {
        return None;
    }
    let total = structured
        .get("element_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Some(format!(
        "0 of {total} elements match query {query:?}. A query is a case-insensitive \
         substring of a row's role, label, value or id; \"a|b\" matches either. Try a \
         shorter or different word, or read without query."
    ))
}

/// Append `line` to the platform's tree block, after whatever tree or note it
/// ends with. Only a read that walked a tree has one: its first line is the
/// `window_id=… elements=N` header, which a capture-only read lacks.
fn append_to_tree_block(content: &mut [Content], line: &str) {
    let block = content.iter_mut().find_map(|part| match part {
        Content::Text { text, .. }
            if text.starts_with("window_id=")
                && text
                    .lines()
                    .next()
                    .is_some_and(|h| h.contains(" elements=")) =>
        {
            Some(text)
        }
        _ => None,
    });
    if let Some(text) = block {
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(line);
    }
}

/// Walk diagnostics cost every read context and no caller acts on them:
/// `truncated` and the truncation hint (built from them above) already say
/// when a walk stopped early. `verbose:true` keeps them.
fn drop_walk_diagnostics(opts: &ViewOptions, structured: &mut Value) {
    if opts.verbose {
        return;
    }
    if let Some(obj) = structured.as_object_mut() {
        for key in [
            "nodes_pending",
            "nodes_visited",
            "walk_elapsed_ms",
            "screenshot_refreshed_snapshot",
        ] {
            obj.remove(key);
        }
    }
}

/// `since` value that names the window's most recent read of the same view.
pub const SINCE_LATEST: &str = "latest";

/// The header line telling the caller how to address rows, with this read's
/// real snapshot id and, for a truncated read, where its rows end.
fn token_hint(snapshot_id: &str, md: &str, truncated: bool) -> String {
    let rows = parse_rows(md);
    let example = rows
        .iter()
        .filter_map(|row| row.index)
        .find(|index| *index > 0)
        .unwrap_or(0);
    let mut hint = format!(
        "\nelement_token for row [N] = {snapshot_id}:N (row [{example}] is \"{snapshot_id}:{example}\")"
    );
    if truncated {
        if let Some(last) = rows.iter().filter_map(|row| row.index).max() {
            hint.push_str(&format!(
                "; this read stops at row [{last}], so rows past it from a larger read are not in {snapshot_id}"
            ));
        }
    }
    hint
}

fn fallback_text(reason: &str) -> &'static str {
    match reason {
        "unknown_snapshot" => "unknown snapshot_id",
        "retired_snapshot" => {
            "that snapshot was retired by a later read of the window or the end of its session, and its element_tokens with it"
        }
        "other_window" => "that snapshot belongs to a different window",
        "view_changed" => "query, max_elements or max_depth differ from that snapshot's read",
        "too_much_changed" => "most of the tree changed",
        "diff_too_large" => "the trees are too large to compare",
        "no_snapshot" => "this read produced no snapshot to compare against",
        "no_baseline" => {
            "no earlier read of this window with the same query, max_elements and max_depth"
        }
        _ => "cannot diff",
    }
}

/// Replace the markdown inside the platform's text block with `body`, and add
/// `header_extra` to the end of that block's first line.
fn rewrite_tree_block(content: &mut [Content], md: &str, header_extra: &str, body: &str) {
    if md.is_empty() {
        return;
    }
    for part in content.iter_mut() {
        let Content::Text { text, .. } = part else {
            continue;
        };
        let Some(pos) = text.find(md) else { continue };
        let prefix = &text[..pos];
        let suffix = &text[pos + md.len()..];
        let mut out = String::with_capacity(text.len());
        match prefix.find('\n') {
            Some(nl) => {
                out.push_str(&prefix[..nl]);
                out.push_str(header_extra);
                out.push_str(&prefix[nl..]);
            }
            None => {
                out.push_str(prefix);
                out.push_str(header_extra);
                out.push('\n');
            }
        }
        out.push_str(body);
        out.push_str(suffix);
        *text = out;
        return;
    }
}

fn trim_metadata(opts: &ViewOptions, structured: &mut Value) {
    if opts.verbose {
        return;
    }
    let degraded = structured.get("degraded").and_then(Value::as_bool) == Some(true);
    if let Some(obj) = structured.as_object_mut() {
        obj.remove("_note");
        // Linux restates the pixel-coordinate convention on every read; the
        // tool description already carries it.
        obj.remove("frame_note");

        if !degraded {
            obj.remove("background_input");
        }
    }
}

/// Keep `elements` per the requested format. `keep` limits them to the given
/// element indices (diff reads).
///
/// `observations` (display-only rows) travel with `elements`. The Markdown
/// tree and a diff already render those rows, so either drops them.
fn retain_elements(
    structured: &mut Value,
    format: TreeFormat,
    keep: Option<&std::collections::HashSet<u64>>,
) {
    let Some(obj) = structured.as_object_mut() else {
        return;
    };
    if format == TreeFormat::Markdown || keep.is_some() {
        obj.remove("observations");
        obj.remove("observations_truncated");
    }
    if format == TreeFormat::Markdown {
        obj.remove("elements");
        return;
    }
    if let (Some(keep), Some(Value::Array(elements))) = (keep, obj.get_mut("elements")) {
        elements.retain(|e| {
            e.get("element_index")
                .and_then(Value::as_u64)
                .is_some_and(|i| keep.contains(&i))
        });
        // `returned_element_count` counts the `elements` this response carries.
        let returned = elements.len();
        if let Some(count) = obj.get_mut("returned_element_count") {
            *count = json!(returned);
        }
    }
}

fn truncation_line(structured: &Value, key: &ViewKey) -> Option<String> {
    if structured.get("truncated").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let reason = structured
        .get("truncation_reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    if reason != "node_budget" {
        return None;
    }
    let pending = structured
        .get("nodes_pending")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Some(format!(
        "Tree truncated at max_elements={} ({pending} more node(s) not shown). Pass a larger max_elements, or query/max_depth to reach the rest.",
        key.max_elements
    ))
}

// ── rows of earlier reads ─────────────────────────────────────────────────

/// One row of an earlier read, as that read rendered it.
pub(crate) struct StoredRow {
    pub pid: i64,
    pub window_id: u64,
    /// The markdown row, e.g. `- [14] AXButton "Save" [actions=[press]]`.
    pub line: String,
}

/// Row `[index]` of the read that produced `snapshot_id`, while its snapshot
/// is current or recently retired. Lets a caller holding a stale element
/// token find the same element again by what it was.
pub(crate) fn snapshot_row(
    snapshots: &dyn SnapshotRows,
    snapshot_id: &str,
    index: u64,
) -> Option<StoredRow> {
    let snapshot = snapshots.snapshot_rows(parse_snapshot_handle(snapshot_id)?)?;
    let marker = format!("[{index}] ");
    let line = snapshot
        .rows
        .markdown
        .lines()
        .map(str::trim)
        .find(|line| {
            line.strip_prefix("- ")
                .is_some_and(|rest| rest.starts_with(&marker))
        })?
        .to_owned();
    Some(StoredRow {
        pid: i64::from(snapshot.pid),
        window_id: snapshot.window_id,
        line,
    })
}

/// The menu path of row `[index]` of the read that produced `snapshot_id`,
/// when that row is an item in the app's menu bar: the labels of its
/// AXMenuBarItem and AXMenuItem ancestors, then its own. `None` for any
/// other row.
pub(crate) fn snapshot_menu_path(
    snapshots: &dyn SnapshotRows,
    snapshot_id: &str,
    index: u64,
) -> Option<Vec<String>> {
    let snapshot = snapshots.snapshot_rows(parse_snapshot_handle(snapshot_id)?)?;
    menu_path_in(&snapshot.rows.markdown, index)
}

fn menu_path_in(markdown: &str, index: u64) -> Option<Vec<String>> {
    let lines: Vec<&str> = markdown.lines().collect();
    let marker = format!("[{index}] ");
    let at = lines.iter().position(|line| {
        line.trim_start()
            .strip_prefix("- ")
            .is_some_and(|rest| rest.starts_with(&marker))
    })?;
    let indent = |line: &str| line.len() - line.trim_start().len();
    let item = |line: &str| -> Option<(String, String)> {
        let rest = line.trim_start().strip_prefix("- ")?;
        let rest = rest
            .strip_prefix('[')
            .and_then(|r| r.split_once("] ").map(|(_, r)| r))
            .unwrap_or(rest);
        let (role, rest) = rest.split_once(' ').unwrap_or((rest, ""));
        let label = rest
            .trim_start()
            .strip_prefix('"')
            .and_then(|r| r.split_once('"').map(|(label, _)| label.to_owned()))
            .unwrap_or_default();
        Some((role.to_owned(), label))
    };
    let (role, label) = item(lines[at])?;
    if !matches!(role.as_str(), "AXMenuItem" | "AXMenuBarItem") || label.is_empty() {
        return None;
    }
    let mut path = vec![label];
    let mut level = indent(lines[at]);
    for line in lines[..at].iter().rev() {
        if indent(line) >= level {
            continue;
        }
        level = indent(line);
        let (role, label) = item(line)?;
        match role.as_str() {
            "AXMenuBar" => {
                path.reverse();
                return Some(path);
            }
            "AXMenuItem" | "AXMenuBarItem" if !label.is_empty() => path.push(label),
            "AXMenu" => {}
            _ => return None,
        }
    }
    None
}

#[cfg(test)]
#[test]
fn menu_paths_come_from_the_menu_bar_ancestors() {
    let md = "- [0] AXWindow \"Doc\"\n  - [3] AXButton \"OK\"\n- [27] AXMenuBar\n  - [700] AXMenuBarItem \"Sheet\" [actions=[press]]\n    - [701] AXMenu\n      - [760] AXMenuItem \"Navigate\" [actions=[press]]\n        - [761] AXMenu\n          - [771] AXMenuItem \"To Next Sheet\" [actions=[press]]\n      - [780] AXMenuItem \"Delete Sheet...\"\n";
    assert_eq!(
        menu_path_in(md, 771),
        Some(vec![
            "Sheet".to_owned(),
            "Navigate".to_owned(),
            "To Next Sheet".to_owned()
        ])
    );
    assert_eq!(
        menu_path_in(md, 780),
        Some(vec!["Sheet".to_owned(), "Delete Sheet...".to_owned()])
    );
    assert_eq!(menu_path_in(md, 3), None, "not a menu item");
    assert_eq!(menu_path_in(md, 999), None);
}

fn resolve_since(
    since: &str,
    current: Option<u32>,
    md: &str,
    ctx: &ViewContext<'_>,
) -> SinceOutcome {
    let Some(current) = current else {
        return SinceOutcome::Fallback("no_snapshot");
    };
    let base = match parse_snapshot_handle(since) {
        Some(since) => ctx.snapshots.since_base(current, since),
        None => SinceBase::Unknown,
    };
    let (pid, window_id, old) = match base {
        SinceBase::Rows {
            pid,
            window_id,
            rows,
        } => (pid, window_id, rows),
        SinceBase::Retired => return SinceOutcome::Fallback("retired_snapshot"),
        SinceBase::Unknown => return SinceOutcome::Fallback("unknown_snapshot"),
    };
    if i64::from(pid) != ctx.pid || window_id != ctx.window_id {
        return SinceOutcome::Fallback("other_window");
    }
    if old.key != ctx.key {
        return SinceOutcome::Fallback("view_changed");
    }
    match diff_markdown(&old.markdown, md) {
        Err(DiffError::TooLarge) => SinceOutcome::Fallback("diff_too_large"),
        Ok(report) => {
            if !report.is_empty() && report.render_len() * 100 > md.len() * DIFF_MAX_PERCENT_OF_FULL
            {
                SinceOutcome::Fallback("too_much_changed")
            } else {
                SinceOutcome::Diff(report)
            }
        }
    }
}

// ── markdown row diff ────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Eq)]
struct Row {
    indent: usize,
    index: Option<u64>,
    /// Row text without indentation and without the `[N]` index.
    key: String,
    /// Role plus identifier or label; pairs a removed row with its changed
    /// replacement.
    identity: String,
    /// Row text as rendered, index included, without indentation.
    text: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct DiffReport {
    added: Vec<Row>,
    changed: Vec<Row>,
    removed: Vec<Row>,
    reindexed: Vec<(u64, u64, i64)>,
}

#[derive(Debug, PartialEq, Eq)]
enum DiffError {
    TooLarge,
}

fn parse_rows(md: &str) -> Vec<Row> {
    let mut rows: Vec<Row> = Vec::new();
    for line in md.lines() {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("- ") {
            let indent = line.len() - trimmed.len();
            let (index, after) = match rest.strip_prefix('[') {
                Some(r) => match r.split_once(']') {
                    Some((n, tail)) if n.parse::<u64>().is_ok() => {
                        (n.parse::<u64>().ok(), tail.trim_start())
                    }
                    _ => (None, rest),
                },
                None => (None, rest),
            };
            rows.push(Row {
                indent,
                index,
                identity: identity_of(indent, after),
                key: after.to_owned(),
                text: rest.to_owned(),
            });
        } else if let Some(last) = rows.last_mut() {
            if !line.trim().is_empty() {
                // Continuation of a multi-line row (an action name with a
                // newline in it).
                last.key.push('\n');
                last.key.push_str(line);
                last.text.push('\n');
                last.text.push_str(line);
            }
        }
    }
    rows
}

fn identity_of(indent: usize, after_index: &str) -> String {
    let role = after_index.split_whitespace().next().unwrap_or("");
    let id = after_index.find("id=").map(|p| {
        let tail = &after_index[p + 3..];
        let end = tail
            .find(|c: char| c.is_whitespace() || c == ']')
            .unwrap_or(tail.len());
        &tail[..end]
    });
    // A quoted string right after the role is the title; after `=` it is the
    // value, which changes and so cannot identify the row.
    let label = after_index
        .split_once(char::is_whitespace)
        .map(|(_, tail)| tail.trim_start())
        .and_then(|tail| tail.strip_prefix('"'))
        .and_then(|tail| tail.split('"').next());
    format!("{indent}|{role}|{}", id.or(label).unwrap_or(""))
}

fn diff_markdown(old_md: &str, new_md: &str) -> Result<DiffReport, DiffError> {
    let old = parse_rows(old_md);
    let new = parse_rows(new_md);
    let ops = diff_ops(&old, &new)?;

    let mut report = DiffReport::default();
    let mut dels: Vec<usize> = Vec::new();
    let mut inss: Vec<usize> = Vec::new();
    // Unchanged rows whose index moved, grouped into runs of equal delta.
    let mut run: Option<(u64, u64, i64)> = None;

    let flush_hunk = |dels: &mut Vec<usize>, inss: &mut Vec<usize>, report: &mut DiffReport| {
        let mut used = vec![false; dels.len()];
        for &i in inss.iter() {
            let pair = dels
                .iter()
                .enumerate()
                .find(|(d, &o)| !used[*d] && old[o].identity == new[i].identity);
            match pair {
                Some((d, _)) => {
                    used[d] = true;
                    report.changed.push(new[i].clone());
                }
                None => report.added.push(new[i].clone()),
            }
        }
        for (d, &o) in dels.iter().enumerate() {
            if !used[d] {
                report.removed.push(old[o].clone());
            }
        }
        dels.clear();
        inss.clear();
    };

    for op in ops {
        match op {
            Op::Del(o) => dels.push(o),
            Op::Ins(n) => inss.push(n),
            Op::Equal(o, n) => {
                flush_hunk(&mut dels, &mut inss, &mut report);
                if let (Some(oi), Some(ni)) = (old[o].index, new[n].index) {
                    let delta = ni as i64 - oi as i64;
                    match (&mut run, delta) {
                        (Some((_, last_old, d)), delta2) if *d == delta2 && delta2 != 0 => {
                            *last_old = oi;
                        }
                        _ => {
                            if let Some(done) = run.take() {
                                report.reindexed.push(done);
                            }
                            if delta != 0 {
                                run = Some((oi, oi, delta));
                            }
                        }
                    }
                }
            }
        }
    }
    flush_hunk(&mut dels, &mut inss, &mut report);
    if let Some(done) = run.take() {
        report.reindexed.push(done);
    }
    Ok(report)
}

enum Op {
    Equal(usize, usize),
    Del(usize),
    Ins(usize),
}

fn diff_ops(old: &[Row], new: &[Row]) -> Result<Vec<Op>, DiffError> {
    let mut prefix = 0;
    while prefix < old.len()
        && prefix < new.len()
        && old[prefix].key == new[prefix].key
        && old[prefix].indent == new[prefix].indent
    {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < old.len() - prefix
        && suffix < new.len() - prefix
        && old[old.len() - 1 - suffix].key == new[new.len() - 1 - suffix].key
        && old[old.len() - 1 - suffix].indent == new[new.len() - 1 - suffix].indent
    {
        suffix += 1;
    }
    let a = &old[prefix..old.len() - suffix];
    let b = &new[prefix..new.len() - suffix];
    let (n, m) = (a.len(), b.len());
    if n.saturating_mul(m) > DIFF_CELL_LIMIT {
        return Err(DiffError::TooLarge);
    }
    let same = |x: &Row, y: &Row| x.key == y.key && x.indent == y.indent;

    let mut ops: Vec<Op> = (0..prefix).map(|i| Op::Equal(i, i)).collect();
    // dp[i][j] = LCS length of a[i..] and b[j..].
    let width = m + 1;
    let mut dp = vec![0u32; (n + 1) * width];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i * width + j] = if same(&a[i], &b[j]) {
                dp[(i + 1) * width + j + 1] + 1
            } else {
                dp[(i + 1) * width + j].max(dp[i * width + j + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if same(&a[i], &b[j]) {
            ops.push(Op::Equal(prefix + i, prefix + j));
            i += 1;
            j += 1;
        } else if dp[(i + 1) * width + j] >= dp[i * width + j + 1] {
            ops.push(Op::Del(prefix + i));
            i += 1;
        } else {
            ops.push(Op::Ins(prefix + j));
            j += 1;
        }
    }
    while i < n {
        ops.push(Op::Del(prefix + i));
        i += 1;
    }
    while j < m {
        ops.push(Op::Ins(prefix + j));
        j += 1;
    }
    for k in 0..suffix {
        ops.push(Op::Equal(old.len() - suffix + k, new.len() - suffix + k));
    }
    Ok(ops)
}

impl DiffReport {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.changed.is_empty() && self.removed.is_empty()
    }

    fn render_len(&self) -> usize {
        self.added
            .iter()
            .chain(&self.changed)
            .chain(&self.removed)
            .map(|r| r.text.len() + 3)
            .sum()
    }

    fn render(&self, since: &str, snapshot_id: Option<&str>, focus: Option<&str>) -> String {
        let new_id = snapshot_id.unwrap_or("the new snapshot");
        if self.is_empty() {
            let mut out = format!("no change since {since}");
            if let Some(focus) = focus {
                out.push_str(&format!("; focused element is {focus}"));
            }
            out.push_str(&format!(
                ". Rows and indices are as before; use snapshot_id {new_id} in element_tokens ({new_id}:N)."
            ));
            return out;
        }
        let mut out = format!(
            "since {since}: {} added, {} changed, {} removed. Use element_tokens {new_id}:N for + and ~ rows and unchanged rows; - ids are from {since}.\n",
            self.added.len(),
            self.changed.len(),
            self.removed.len()
        );
        for row in &self.added {
            out.push_str(&format!("+ {}\n", row.text));
        }
        for row in &self.changed {
            out.push_str(&format!("~ {}\n", row.text));
        }
        for row in &self.removed {
            out.push_str(&format!("- {}\n", row.text));
        }
        const MAX_RUNS: usize = 20;
        for (first_old, last_old, delta) in self.reindexed.iter().take(MAX_RUNS) {
            out.push_str(&format!(
                "reindexed: [{first_old}-{last_old}] -> [{}-{}]\n",
                *first_old as i64 + delta,
                *last_old as i64 + delta
            ));
        }
        if self.reindexed.len() > MAX_RUNS {
            out.push_str("reindexed: more shifted ranges not listed; pass full_output or omit since for a fresh index.\n");
        }
        out.truncate(out.trim_end().len());
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot_store::SnapshotStore;
    use crate::snapshot_test_support::Payload;
    use std::sync::OnceLock;

    fn opts(args: Value) -> ViewOptions {
        ViewOptions::from_args(&args).unwrap()
    }

    #[test]
    fn display_only_is_advertised_in_every_backend_schema() {
        let schema = extend_input_schema(json!({"type": "object", "properties": {}}));
        assert_eq!(schema["properties"]["display_only"]["type"], "boolean");
    }

    #[test]
    fn display_only_requires_a_screenshot_only_read() {
        assert_eq!(display_only(&json!({})).ok(), Some(false));
        assert_eq!(
            display_only(&json!({"display_only": false})).ok(),
            Some(false)
        );
        assert_eq!(
            display_only(&json!({"display_only": true, "include_accessibility_tree": false})).ok(),
            Some(true)
        );
        for args in [
            json!({"display_only": true}),
            json!({"display_only": true, "include_accessibility_tree": true}),
        ] {
            let refusal = display_only(&args).unwrap_err();
            assert_eq!(
                serde_json::to_value(refusal).unwrap(),
                serde_json::to_value(ToolResult::error(DISPLAY_ONLY_NEEDS_NO_TREE)).unwrap()
            );
        }
    }

    #[test]
    fn display_only_response_carries_the_frame_note() {
        let mut structured = json!({"screenshot_width": 800});
        mark_display_only(&mut structured);
        assert_eq!(structured["display_only"], true);
        assert_eq!(structured["frame_note"], DISPLAY_ONLY_FRAME_NOTE);
    }

    const OLD: &str = "- [0] AXWindow \"Doc\"\n  - [1] AXTextField \"Name\" = \"a\" [id=name]\n  - AXStaticText = \"hello\"\n  - [2] AXButton \"Save\" [id=save actions=[press]]\n  - [3] AXButton \"Cancel\" [id=cancel actions=[press]]";

    #[test]
    fn identical_trees_report_no_change() {
        let report = diff_markdown(OLD, OLD).unwrap();
        assert!(report.is_empty());
        let text = report.render(
            "s00000001",
            Some("s00000002"),
            Some("[1] AXTextField \"Name\""),
        );
        assert!(text.starts_with("no change since s00000001; focused element is [1]"));
        assert!(text.contains("s00000002:N"));
    }

    #[test]
    fn value_edit_is_a_change_and_removal_and_addition_are_reported() {
        let new = "- [0] AXWindow \"Doc\"\n  - [1] AXTextField \"Name\" = \"ab\" [id=name]\n  - AXStaticText = \"hello\"\n  - [2] AXButton \"Save\" [id=save actions=[press]]\n  - [3] AXButton \"Help\" [id=help actions=[press]]";
        let report = diff_markdown(OLD, new).unwrap();
        assert_eq!(report.changed.len(), 1);
        assert_eq!(report.changed[0].index, Some(1));
        assert_eq!(report.added.len(), 1);
        assert_eq!(report.removed.len(), 1);
        assert_eq!(report.removed[0].index, Some(3));
        let text = report.render("sA", Some("sB"), None);
        assert!(text.contains("~ [1] AXTextField \"Name\" = \"ab\""));
        assert!(text.contains("+ [3] AXButton \"Help\""));
        assert!(text.contains("- [3] AXButton \"Cancel\""));
    }

    #[test]
    fn inserted_row_reports_reindexed_range() {
        let new = "- [0] AXWindow \"Doc\"\n  - [1] AXTextField \"Name\" = \"a\" [id=name]\n  - AXStaticText = \"hello\"\n  - [2] AXCheckBox \"New\" [id=new]\n  - [3] AXButton \"Save\" [id=save actions=[press]]\n  - [4] AXButton \"Cancel\" [id=cancel actions=[press]]";
        let report = diff_markdown(OLD, new).unwrap();
        assert_eq!(report.added.len(), 1);
        assert!(report.removed.is_empty());
        assert_eq!(report.reindexed, vec![(2, 3, 1)]);
        assert!(report
            .render("sA", Some("sB"), None)
            .contains("reindexed: [2-3] -> [3-4]"));
    }

    #[test]
    fn display_only_text_changes_are_seen() {
        let new = OLD.replace("hello", "goodbye");
        let report = diff_markdown(OLD, &new).unwrap();
        assert_eq!(report.changed.len(), 1);
        assert_eq!(report.changed[0].index, None);
    }

    #[test]
    fn multiline_action_rows_stay_one_row() {
        let md = "- [0] AXWindow\n  - [1] AXButton \"x\" [actions=[press,name:move\ntarget:0x0\nselector:(null)]]\n  - [2] AXButton \"y\"";
        assert_eq!(parse_rows(md).len(), 3);
        assert!(diff_markdown(md, md).unwrap().is_empty());
    }

    #[test]
    fn options_parse_and_defaults() {
        let o = opts(json!({}));
        assert_eq!(o.tree_format, TreeFormat::Markdown);
        assert!(!o.verbose && !o.full_output && o.since.is_none());
        assert_eq!(
            opts(json!({"full_output": true})).tree_format,
            TreeFormat::Both
        );
        assert_eq!(
            opts(json!({"tree_format": "elements"})).tree_format,
            TreeFormat::Elements
        );
        assert!(ViewOptions::from_args(&json!({"tree_format": "xml"})).is_err());
        assert!(ViewOptions::from_args(&json!({"since": 3})).is_err());
        // full_output is a full read, never a diff.
        assert!(opts(json!({"full_output": true, "since": "s00000001"}))
            .since
            .is_none());
    }

    const MAC: WalkLimits = WalkLimits {
        max_elements: 2000,
        max_depth: Some(25),
    };
    const LINUX: WalkLimits = WalkLimits {
        max_elements: 5000,
        max_depth: None,
    };
    const NONE_SAVED: WalkDefaults = WalkDefaults {
        max_elements: None,
        max_depth: None,
    };
    const SAVED: WalkDefaults = WalkDefaults {
        max_elements: Some(800),
        max_depth: Some(10),
    };

    #[test]
    fn max_elements_precedence() {
        let o = opts(json!({}));
        assert_eq!(
            o.max_elements(&json!({}), MAC, NONE_SAVED, false),
            DEFAULT_MAX_ELEMENTS
        );
        assert_eq!(
            o.max_elements(&json!({"max_elements": 900}), MAC, NONE_SAVED, false),
            900
        );
        assert_eq!(o.max_elements(&json!({}), MAC, NONE_SAVED, true), 2000);
        let full = opts(json!({"full_output": true}));
        assert_eq!(
            full.max_elements(&json!({}), LINUX, NONE_SAVED, false),
            5000
        );
    }

    /// A saved default replaces the built-in one on a plain read and nowhere
    /// else: the call's own argument wins, even a smaller one, and query,
    /// full_output and observation reads keep the platform cap (#6345).
    #[test]
    fn a_saved_default_applies_only_where_the_argument_is_omitted() {
        let o = opts(json!({}));
        assert_eq!(o.max_elements(&json!({}), MAC, SAVED, false), 800);
        assert_eq!(o.max_depth(&json!({}), MAC, SAVED, false), Some(10));
        assert_eq!(o.max_depth(&json!({}), LINUX, SAVED, false), Some(10));

        let explicit = json!({"max_elements": 40, "max_depth": 3});
        assert_eq!(o.max_elements(&explicit, MAC, SAVED, false), 40);
        assert_eq!(o.max_depth(&explicit, MAC, SAVED, false), Some(3));
        let explicit_large = json!({"max_elements": 4000, "max_depth": 60});
        assert_eq!(o.max_elements(&explicit_large, MAC, SAVED, false), 4000);
        assert_eq!(o.max_depth(&explicit_large, MAC, SAVED, false), Some(60));

        let query = json!({"query": "Send"});
        assert_eq!(o.max_elements(&query, MAC, SAVED, false), 2000);
        assert_eq!(o.max_depth(&query, MAC, SAVED, false), Some(25));
        assert_eq!(o.max_depth(&query, LINUX, SAVED, false), None);

        let full = opts(json!({"full_output": true}));
        assert_eq!(full.max_elements(&json!({}), MAC, SAVED, false), 2000);
        assert_eq!(full.max_depth(&json!({}), MAC, SAVED, false), Some(25));

        assert_eq!(o.max_elements(&json!({}), MAC, SAVED, true), 2000);
        assert_eq!(o.max_depth(&json!({}), MAC, SAVED, true), Some(25));
    }

    #[test]
    fn max_depth_without_a_saved_default_is_the_platform_cap() {
        let o = opts(json!({}));
        assert_eq!(o.max_depth(&json!({}), MAC, NONE_SAVED, false), Some(25));
        assert_eq!(o.max_depth(&json!({}), LINUX, NONE_SAVED, false), None);
        assert_eq!(
            o.max_depth(&json!({"max_depth": 0}), LINUX, NONE_SAVED, false),
            Some(1)
        );
    }

    #[test]
    fn query_reads_search_past_a_small_node_budget() {
        let o = opts(json!({}));
        assert_eq!(
            o.max_elements(&json!({"query": "Log"}), MAC, NONE_SAVED, false),
            2000
        );
        assert_eq!(
            o.max_elements(
                &json!({"query": "Log", "max_elements": 80}),
                MAC,
                NONE_SAVED,
                false
            ),
            2000
        );
        assert_eq!(
            o.max_elements(
                &json!({"query": "Log", "max_elements": 3000}),
                MAC,
                NONE_SAVED,
                false
            ),
            3000
        );
        // A blank query is no query.
        assert_eq!(
            o.max_elements(
                &json!({"query": "  ", "max_elements": 80}),
                MAC,
                NONE_SAVED,
                false
            ),
            80
        );
    }

    fn payload(sid: &str, md: &str) -> (Vec<Content>, Value) {
        let content = vec![
            Content::image_png("AAAA".into()),
            Content::text(format!("window_id=7 pid=9 size=10x10 elements=4\n\n{md}")),
        ];
        let structured = json!({
            "window_id": 7, "pid": 9, "snapshot_id": sid,
            "tree_markdown": md,
            "elements": [{"element_index": 1}, {"element_index": 2}],
            "observations": [{"role": "AXStaticText", "depth": 1, "value": "6"}],
            "_note": "n", "background_input": {"routes": []},
            "element_count": 4
        });
        (content, structured)
    }

    /// A store for reads whose snapshot ids no test publishes, so keeping
    /// their rows is a no-op.
    fn unpublished() -> &'static SnapshotStore<Payload> {
        static STORE: OnceLock<SnapshotStore<Payload>> = OnceLock::new();
        STORE.get_or_init(SnapshotStore::new)
    }

    fn ctx(window_id: u64) -> ViewContext<'static> {
        ctx_in(unpublished(), window_id)
    }

    fn ctx_in(store: &SnapshotStore<Payload>, window_id: u64) -> ViewContext<'_> {
        ViewContext {
            pid: 9,
            window_id,
            key: ViewKey {
                query: None,
                max_elements: 250,
                max_depth: None,
            },
            snapshots: store,
            focus_probe: None,
        }
    }

    /// A backend's read of `window_id` in `session`: it publishes a snapshot
    /// first, then hands its payload to `apply`.
    fn read_in(
        store: &SnapshotStore<Payload>,
        session: Option<&str>,
        window_id: u64,
        md: &str,
    ) -> (Vec<Content>, Value) {
        let (id, _) = store
            .publish_for_session(9, window_id, Payload(vec![0]), session, None)
            .unwrap();
        payload(&format_snapshot_id(id), md)
    }

    fn read(store: &SnapshotStore<Payload>, window_id: u64, md: &str) -> (Vec<Content>, Value) {
        read_in(store, None, window_id, md)
    }

    fn sid(structured: &Value) -> String {
        structured["snapshot_id"].as_str().unwrap().to_owned()
    }

    fn text_of(content: &[Content]) -> String {
        content
            .iter()
            .find_map(|c| match c {
                Content::Text { text, .. } => Some(text.clone()),
                _ => None,
            })
            .unwrap()
    }

    #[test]
    fn default_read_is_markdown_only_without_noise() {
        let (mut content, mut s) = payload("s000000a1", OLD);
        apply(&opts(json!({})), &ctx(7001), &mut content, &mut s);
        assert!(s.get("elements").is_none());
        assert!(s.get("observations").is_none());
        assert!(s.get("_note").is_none());
        assert!(s.get("background_input").is_none());
        assert_eq!(s["tree_markdown"], OLD);
        assert_eq!(s["tree_format"], "markdown");
        let text = text_of(&content);
        let revision = s["ui_tree_revision"].as_u64().unwrap();
        assert!(text.starts_with(&format!(
            "window_id=7 pid=9 size=10x10 elements=4 snapshot_id=s000000a1 ui_tree_revision={revision}\n"
        )));
        assert!(text.contains("element_token for row [N] = s000000a1:N"));
        assert!(text.contains("row [1] is \"s000000a1:1\""));
        assert!(!text.contains("this read stops at row"));
        assert!(text.ends_with(OLD));
    }

    #[test]
    fn truncated_read_names_its_last_row() {
        let (mut content, mut s) = payload("s000000f4", OLD);
        s["truncated"] = json!(true);
        s["truncation_reason"] = json!("timeout");
        apply(&opts(json!({})), &ctx(7101), &mut content, &mut s);
        let last = parse_rows(OLD)
            .iter()
            .filter_map(|row| row.index)
            .max()
            .unwrap();
        assert!(text_of(&content).contains(&format!(
            "this read stops at row [{last}], so rows past it from a larger read are not in s000000f4"
        )));
    }

    #[test]
    fn since_null_strings_mean_no_baseline_and_truncated_diffs_say_where_they_stop() {
        for spelled in ["null", "None", " "] {
            assert_eq!(opts(json!({ "since": spelled })).since, None, "{spelled:?}");
        }
        let store = SnapshotStore::new();
        let window = 7103;
        let (mut c1, mut s1) = read(&store, window, OLD);
        apply(&opts(json!({})), &ctx_in(&store, window), &mut c1, &mut s1);
        let (mut c2, mut s2) = read(&store, window, OLD);
        s2["truncated"] = json!(true);
        apply(
            &opts(json!({"since": "latest"})),
            &ctx_in(&store, window),
            &mut c2,
            &mut s2,
        );
        assert_eq!(s2["since_status"], "no_change");
        assert!(text_of(&c2).contains(&format!(
            "this read stops at row [3]: rows past it from a larger read are not in {}",
            sid(&s2)
        )));
    }

    #[test]
    fn since_latest_diffs_against_the_last_read_of_the_same_view() {
        let store = SnapshotStore::new();
        let window = 7102;
        // No earlier read: full read, stated.
        let (mut c0, mut s0) = read(&store, window, OLD);
        apply(
            &opts(json!({"since": "latest"})),
            &ctx_in(&store, window),
            &mut c0,
            &mut s0,
        );
        assert_eq!(s0["since_status"], "no_baseline");
        assert_eq!(s0["tree_markdown"], OLD);
        assert!(text_of(&c0).contains("since=latest: no earlier read of this window"));

        // Another session's read with another view is not the baseline; the
        // last same-view read is.
        let mut narrow = ctx_in(&store, window);
        narrow.key.query = Some("Save".into());
        let (mut c1, mut s1) = read_in(&store, Some("other"), window, OLD);
        apply(&opts(json!({})), &narrow, &mut c1, &mut s1);

        let edited = OLD.replace("\"a\"", "\"ab\"");
        let (mut c2, mut s2) = read(&store, window, &edited);
        apply(
            &opts(json!({"since": "latest"})),
            &ctx_in(&store, window),
            &mut c2,
            &mut s2,
        );
        assert_eq!(s2["since_status"], "diff");
        assert_eq!(s2["since"], sid(&s0));
        assert!(text_of(&c2).contains(&format!("since {}:", sid(&s0))));

        let (mut c3, mut s3) = read(&store, window, &edited);
        apply(
            &opts(json!({"since": "LATEST"})),
            &ctx_in(&store, window),
            &mut c3,
            &mut s3,
        );
        assert_eq!(s3["since_status"], "no_change");
        assert_eq!(s3["since"], sid(&s2));

        // This session's own read with another view retired the last
        // same-view read, and latest says so rather than diffing against it.
        let (mut c4, mut s4) = read(&store, window, &edited);
        apply(&opts(json!({})), &narrow, &mut c4, &mut s4);
        let (mut c5, mut s5) = read(&store, window, &edited);
        apply(
            &opts(json!({"since": "latest"})),
            &ctx_in(&store, window),
            &mut c5,
            &mut s5,
        );
        assert_eq!(s5["since_status"], "retired_snapshot");
        assert_eq!(s5["since"], sid(&s3));
        assert_eq!(s5["tree_markdown"], edited);
        assert!(text_of(&c5).contains(&format!(
            "since={}: that snapshot was retired by a later read",
            sid(&s3)
        )));
    }

    #[test]
    fn ui_tree_revision_holds_on_no_change_and_moves_on_a_diff() {
        let store = SnapshotStore::new();
        let window = 7201;
        let (mut c0, mut s0) = read(&store, window, OLD);
        apply(&opts(json!({})), &ctx_in(&store, window), &mut c0, &mut s0);
        let first = s0["ui_tree_revision"].as_u64().unwrap();

        let (mut c1, mut s1) = read(&store, window, OLD);
        apply(
            &opts(json!({"since": sid(&s0)})),
            &ctx_in(&store, window),
            &mut c1,
            &mut s1,
        );
        assert_eq!(s1["since_status"], "no_change");
        assert_eq!(s1["ui_tree_revision"], first);

        let edited = OLD.replace("\"a\"", "\"ab\"");
        let (mut c2, mut s2) = read(&store, window, &edited);
        apply(
            &opts(json!({"since": sid(&s1)})),
            &ctx_in(&store, window),
            &mut c2,
            &mut s2,
        );
        assert_eq!(s2["since_status"], "diff");
        let moved = s2["ui_tree_revision"].as_u64().unwrap();
        assert!(moved > first, "{moved} > {first}");
        assert!(text_of(&c2).contains(&format!("ui_tree_revision={moved}")));
    }

    #[test]
    fn a_tree_emptied_moves_the_revision_and_a_screenshot_only_read_does_not() {
        let (mut c0, mut s0) = payload("s0000c3b3", OLD);
        apply(&opts(json!({})), &ctx(7202), &mut c0, &mut s0);
        let first = s0["ui_tree_revision"].as_u64().unwrap();

        let (mut c1, mut s1) = payload("s0000c3b4", "");
        let screenshot_only = opts(json!({"include_accessibility_tree": false}));
        apply(&screenshot_only, &ctx(7202), &mut c1, &mut s1);
        assert!(s1.get("ui_tree_revision").is_none());
        assert!(!text_of(&c1).contains("ui_tree_revision"));
        assert_eq!(crate::ui_tree_revision::current(9, 7202), Some(first));

        let (mut c2, mut s2) = payload("s0000c3b5", "");
        apply(&opts(json!({})), &ctx(7202), &mut c2, &mut s2);
        let emptied = s2["ui_tree_revision"].as_u64().unwrap();
        assert!(emptied > first, "{emptied} > {first}");
    }

    fn query_ctx(window_id: u64, query: &str) -> ViewContext<'static> {
        let mut ctx = ctx(window_id);
        ctx.key.query = Some(query.into());
        ctx
    }

    #[test]
    fn a_query_that_matches_nothing_says_so() {
        // What a backend renders when its filtered tree is empty.
        let (mut content, mut s) = payload("s000000i1", "");
        s["element_count"] = json!(150);
        apply(
            &opts(json!({})),
            &query_ctx(7030, "Build|Reload"),
            &mut content,
            &mut s,
        );
        let text = text_of(&content);
        let revision = s["ui_tree_revision"].as_u64().unwrap();
        assert!(text.starts_with(&format!(
            "window_id=7 pid=9 size=10x10 elements=4 snapshot_id=s000000i1 ui_tree_revision={revision}\n"
        )));
        assert!(
            text.contains("0 of 150 elements match query \"Build|Reload\"."),
            "{text}"
        );
        assert!(text.contains("\"a|b\" matches either"));
    }

    #[test]
    fn a_zero_match_line_follows_a_walk_note() {
        // macOS appends its walk note to the (empty) filtered tree.
        let md = "\n⚠️ PARTIAL TREE: walk stopped";
        let (mut content, mut s) = payload("s000000i2", md);
        apply(
            &opts(json!({})),
            &query_ctx(7031, "Settings"),
            &mut content,
            &mut s,
        );
        let text = text_of(&content);
        assert!(
            text.contains("PARTIAL TREE: walk stopped\n0 of 4 elements match query \"Settings\".")
        );
    }

    #[test]
    fn a_full_output_read_still_says_its_query_matched_nothing() {
        let (mut content, mut s) = payload("s000000i5", "");
        let before = s.clone();
        apply(
            &opts(json!({"full_output": true})),
            &query_ctx(7035, "Build|Reload"),
            &mut content,
            &mut s,
        );
        s.as_object_mut().unwrap().remove("ui_tree_revision");
        assert_eq!(s, before);
        assert!(text_of(&content).ends_with("\n0 of 4 elements match query \"Build|Reload\". A query is a case-insensitive substring of a row's role, label, value or id; \"a|b\" matches either. Try a shorter or different word, or read without query."));
    }

    #[test]
    fn a_capture_only_read_with_a_query_adds_no_line() {
        let mut content = vec![Content::text("window_id=7 pid=9 size=10x10")];
        let mut s = json!({"window_id": 7, "pid": 9, "tree_markdown": "", "element_count": 0});
        apply(
            &opts(json!({"include_accessibility_tree": false})),
            &query_ctx(7034, "Settings"),
            &mut content,
            &mut s,
        );
        assert_eq!(text_of(&content), "window_id=7 pid=9 size=10x10");
    }

    #[test]
    fn a_query_with_matches_and_a_read_without_query_add_no_line() {
        let (mut content, mut s) = payload("s000000i3", OLD);
        apply(
            &opts(json!({})),
            &query_ctx(7032, "Save"),
            &mut content,
            &mut s,
        );
        assert!(!text_of(&content).contains("elements match query"));
        let (mut content, mut s) = payload("s000000i4", "");
        apply(&opts(json!({})), &ctx(7033), &mut content, &mut s);
        assert!(!text_of(&content).contains("elements match query"));
    }

    #[test]
    fn text_snapshot_identity_resolves_and_rejects_stale_targets() {
        use crate::element_token::{format_snapshot_id, ResolvedElement};
        use crate::snapshot_store::{SnapshotPayload, SnapshotStore};
        struct Rows;
        impl SnapshotPayload for Rows {
            type Element = usize;
            fn len(&self) -> usize {
                2
            }
            fn retain(&self, index: usize) -> Option<usize> {
                (index < 2).then_some(index)
            }
        }
        for args in [
            json!({}),
            json!({"full_output": true}),
            json!({"tree_format": "elements"}),
        ] {
            let store = SnapshotStore::new();
            let id = store.publish(9, 7, Rows);
            let sid = format_snapshot_id(id);
            let (mut content, mut structured) = payload(&sid, OLD);
            apply(&opts(args), &ctx(7), &mut content, &mut structured);
            let text = text_of(&content);
            let handle = text
                .lines()
                .next()
                .unwrap()
                .split_whitespace()
                .find_map(|field| field.strip_prefix("snapshot_id="))
                .unwrap();
            assert_eq!(handle, structured["snapshot_id"].as_str().unwrap());
            assert_eq!(text.matches("snapshot_id=").count(), 1);
            let target = json!({"element_token": format!("{handle}:1"), "window_id": 7});
            assert!(matches!(
                store.resolve(9, &target).unwrap(),
                ResolvedElement::Element {
                    window_id: 7,
                    element_index: 1,
                    element: 1
                }
            ));
            let wrong_window = json!({"element_token": format!("{handle}:1"), "window_id": 8});
            assert_eq!(
                store
                    .resolve(9, &wrong_window)
                    .unwrap_err()
                    .structured_content
                    .unwrap()["refusal"]["code"],
                "conflicting_element_target"
            );
            store.publish(9, 7, Rows);
            assert_eq!(
                store
                    .resolve(9, &target)
                    .unwrap_err()
                    .structured_content
                    .unwrap()["refusal"]["code"],
                "stale_element_token"
            );
        }
    }

    #[test]
    fn empty_tree_identity_is_visible_only_when_published() {
        for args in [json!({}), json!({"full_output": true})] {
            for published in [true, false] {
                let (mut content, mut structured) = payload("s000000a2", "");
                if !published {
                    structured.as_object_mut().unwrap().remove("snapshot_id");
                }
                apply(&opts(args.clone()), &ctx(7), &mut content, &mut structured);
                assert_eq!(
                    text_of(&content).contains("snapshot_id=s000000a2"),
                    published
                );
            }
        }
    }

    #[test]
    fn full_output_preserves_payload_and_adds_text_identity() {
        let (mut content, mut s) = payload("s000000a2", OLD);
        let before = s.clone();
        let text_before = text_of(&content);
        apply(
            &opts(json!({"full_output": true})),
            &ctx(7002),
            &mut content,
            &mut s,
        );
        let revision = s
            .as_object_mut()
            .unwrap()
            .remove("ui_tree_revision")
            .unwrap();
        assert_eq!(s, before);
        assert_eq!(
            text_of(&content),
            text_before.replacen(
                "elements=4",
                &format!("elements=4 snapshot_id=s000000a2 ui_tree_revision={revision}"),
                1
            )
        );
        assert_eq!(s["elements"], before["elements"]);
        assert_eq!(s["_note"], before["_note"]);
        assert_eq!(s["background_input"], before["background_input"]);
        assert_eq!(s["tree_markdown"], OLD);
    }

    #[test]
    fn elements_format_drops_markdown() {
        let (mut content, mut s) = payload("s000000a3", OLD);
        apply(
            &opts(json!({"tree_format": "elements"})),
            &ctx(7003),
            &mut content,
            &mut s,
        );
        assert!(s.get("tree_markdown").is_none());
        assert_eq!(s["elements"].as_array().unwrap().len(), 2);
        assert_eq!(
            s["observations"],
            json!([{"role": "AXStaticText", "depth": 1, "value": "6"}])
        );
        assert!(!text_of(&content).contains("AXButton"));
    }

    #[test]
    fn since_returns_diff_then_falls_back() {
        let store = SnapshotStore::new();
        let window = 7004;
        let at = |window| ctx_in(&store, window);
        let (mut c1, mut s1) = read(&store, window, OLD);
        apply(&opts(json!({})), &at(window), &mut c1, &mut s1);

        // Unchanged tree, against the snapshot this read replaced.
        let (mut c2, mut s2) = read(&store, window, OLD);
        apply(
            &opts(json!({ "since": sid(&s1) })),
            &at(window),
            &mut c2,
            &mut s2,
        );
        assert_eq!(s2["since_status"], "no_change");
        assert!(s2.get("tree_markdown").is_none());
        assert!(text_of(&c2).contains(&format!("no change since {}", sid(&s1))));

        // One edit, chained against the previous snapshot.
        let edited = OLD.replace("\"a\"", "\"ab\"");
        let (mut c3, mut s3) = read(&store, window, &edited);
        apply(
            &opts(json!({ "since": sid(&s2) })),
            &at(window),
            &mut c3,
            &mut s3,
        );
        assert_eq!(s3["since_status"], "diff");
        assert_eq!(s3["diff_counts"]["changed"], 1);
        assert!(text_of(&c3).contains("~ [1] AXTextField"));
        assert!(!text_of(&c3).contains("AXButton \"Save\""));
        assert!(s3.get("elements").is_none());

        // Unknown snapshot falls back to the full read.
        let (mut c4, mut s4) = read(&store, window, &edited);
        apply(
            &opts(json!({"since": "sfffffff0"})),
            &at(window),
            &mut c4,
            &mut s4,
        );
        assert_eq!(s4["since_status"], "unknown_snapshot");
        assert_eq!(s4["tree_markdown"], edited);
        assert!(text_of(&c4).contains("unknown snapshot_id; full read follows"));

        // A snapshot an earlier read retired is no base, as its tokens are not.
        let (mut c5, mut s5) = read(&store, window, &edited);
        apply(
            &opts(json!({ "since": sid(&s3) })),
            &at(window),
            &mut c5,
            &mut s5,
        );
        assert_eq!(s5["since_status"], "retired_snapshot");
        assert_eq!(s5["tree_markdown"], edited);

        // Another window's snapshot is not a baseline.
        let (mut c6, mut s6) = read(&store, window + 1, &edited);
        apply(
            &opts(json!({ "since": sid(&s5) })),
            &at(window + 1),
            &mut c6,
            &mut s6,
        );
        assert_eq!(s6["since_status"], "other_window");
    }

    #[test]
    fn retiring_a_snapshot_retires_its_diff_base() {
        let store = SnapshotStore::new();
        let since = |store: &SnapshotStore<Payload>, window, base: &str| {
            let (mut c, mut s) = read(store, window, OLD);
            apply(
                &opts(json!({ "since": base })),
                &ctx_in(store, window),
                &mut c,
                &mut s,
            );
            s["since_status"].clone()
        };

        // Evicted: this session's reads of eight other windows of the process
        // push the first window's snapshot out of the store.
        let (mut c, mut first) = read(&store, 7201, OLD);
        apply(&opts(json!({})), &ctx_in(&store, 7201), &mut c, &mut first);
        for window in 7202..7202 + crate::element_token::LRU_CAP_PER_PID as u64 {
            let (mut c, mut s) = read(&store, window, OLD);
            apply(&opts(json!({})), &ctx_in(&store, window), &mut c, &mut s);
        }
        assert_eq!(since(&store, 7201, &sid(&first)), "retired_snapshot");

        // Ended: a session's end retires its snapshots and their bases.
        let (mut c, mut ended) = read_in(&store, Some("ending"), 7301, OLD);
        apply(&opts(json!({})), &ctx_in(&store, 7301), &mut c, &mut ended);
        assert_eq!(store.retire_session_screenshots("ending"), 1);
        assert_eq!(since(&store, 7301, &sid(&ended)), "retired_snapshot");

        // Removed: the window's snapshot dropped without a new read.
        let (mut c, mut removed) = read(&store, 7401, OLD);
        apply(
            &opts(json!({})),
            &ctx_in(&store, 7401),
            &mut c,
            &mut removed,
        );
        store.remove(9, 7401, None);
        assert_eq!(since(&store, 7401, &sid(&removed)), "retired_snapshot");
    }

    #[test]
    fn a_live_snapshot_keeps_its_diff_base_however_much_else_is_read() {
        let store = SnapshotStore::new();
        let window = 7501;
        let (mut c, mut kept) = read_in(&store, Some("keeper"), window, OLD);
        apply(&opts(json!({})), &ctx_in(&store, window), &mut c, &mut kept);
        // More reads of the same window, by other sessions, than any count
        // the store could hold, and more of other windows than that.
        for n in 0..40 {
            let (mut c, mut s) = read_in(&store, Some(&format!("other-{n}")), window, OLD);
            apply(&opts(json!({})), &ctx_in(&store, window), &mut c, &mut s);
            let (mut c, mut s) = read_in(&store, Some("busy"), 7600 + n, OLD);
            apply(&opts(json!({})), &ctx_in(&store, 7600 + n), &mut c, &mut s);
        }
        // The keeper's snapshot is still current, so is its base.
        let edited = OLD.replace("\"a\"", "\"ab\"");
        let (mut c, mut s) = read_in(&store, Some("reader"), window, &edited);
        apply(
            &opts(json!({ "since": sid(&kept) })),
            &ctx_in(&store, window),
            &mut c,
            &mut s,
        );
        assert_eq!(s["since_status"], "diff");
        assert_eq!(s["diff_counts"]["changed"], 1);
    }

    #[test]
    fn an_elements_diff_counts_only_the_elements_it_returns() {
        use cua_driver_contract::{ToolOutput, WindowStateOutput};
        // A backend's read: every actionable row of OLD, counted as returned.
        let store = SnapshotStore::new();
        let read = |window: u64, md: &str| {
            let (content, mut s) = read(&store, window, md);
            s["elements"] = json!([
                {"element_index": 1, "role": "AXTextField", "depth": 1},
                {"element_index": 2, "role": "AXButton", "depth": 1},
                {"element_index": 3, "role": "AXButton", "depth": 1}
            ]);
            s["total_element_count"] = json!(4);
            s["returned_element_count"] = json!(3);
            (content, s)
        };
        let edited = OLD.replace("\"a\"", "\"ab\"");
        for (window, format) in [(7020, "elements"), (7021, "both")] {
            let (mut c1, mut s1) = read(window, OLD);
            apply(
                &opts(json!({ "tree_format": format })),
                &ctx_in(&store, window),
                &mut c1,
                &mut s1,
            );
            let (mut c2, mut s2) = read(window, &edited);
            apply(
                &opts(json!({ "tree_format": format, "since": "latest" })),
                &ctx_in(&store, window),
                &mut c2,
                &mut s2,
            );
            let output: WindowStateOutput = serde_json::from_value(s2.clone()).unwrap();
            assert_eq!(output.validate(), Ok(()), "{format}");
            assert_eq!(s2["since_status"], "diff", "{format}");
            assert!(s2.get("observations").is_none(), "{format}");
            assert_eq!(
                s2["elements"],
                json!([{"element_index": 1, "role": "AXTextField", "depth": 1}]),
                "{format}"
            );
            assert_eq!(s2["returned_element_count"], 1, "{format}");
            assert_eq!(s2["total_element_count"], 4, "{format}");

            // No change: no elements, and a count of none.
            let (mut c3, mut s3) = read(window, &edited);
            apply(
                &opts(json!({ "tree_format": format, "since": "latest" })),
                &ctx_in(&store, window),
                &mut c3,
                &mut s3,
            );
            let output: WindowStateOutput = serde_json::from_value(s3.clone()).unwrap();
            assert_eq!(output.validate(), Ok(()), "{format}");
            assert_eq!(s3["since_status"], "no_change", "{format}");
            assert_eq!(s3["elements"], json!([]), "{format}");
            assert_eq!(s3["returned_element_count"], 0, "{format}");
        }
    }

    #[test]
    fn a_rewritten_tree_falls_back_to_full() {
        let store = SnapshotStore::new();
        let window = 7005;
        let (mut c1, mut s1) = read(&store, window, OLD);
        apply(&opts(json!({})), &ctx_in(&store, window), &mut c1, &mut s1);
        let other = "- [0] AXWindow \"Other\"\n  - [1] AXList \"x\"\n  - [2] AXButton \"Q\"\n  - [3] AXButton \"R\"\n  - [4] AXButton \"S\"";
        let (mut c2, mut s2) = read(&store, window, other);
        apply(
            &opts(json!({ "since": sid(&s1) })),
            &ctx_in(&store, window),
            &mut c2,
            &mut s2,
        );
        assert_eq!(s2["since_status"], "too_much_changed");
        assert_eq!(s2["tree_markdown"], other);
    }

    #[test]
    fn node_budget_truncation_is_stated() {
        let (mut content, mut s) = payload("s000000d1", OLD);
        s["truncated"] = json!(true);
        s["truncation_reason"] = json!("node_budget");
        s["nodes_pending"] = json!(40);
        apply(&opts(json!({})), &ctx(7006), &mut content, &mut s);
        let text = text_of(&content);
        assert!(text.contains("Tree truncated at max_elements=250 (40 more node(s) not shown)"));
        assert!(s["truncation_hint"]
            .as_str()
            .unwrap()
            .contains("larger max_elements"));
    }

    #[test]
    fn walk_diagnostics_are_dropped_unless_verbose() {
        let (mut content, mut s) = payload("s000000d2", OLD);
        s["nodes_visited"] = json!(261);
        s["walk_elapsed_ms"] = json!(149);
        apply(&opts(json!({})), &ctx(7016), &mut content, &mut s);
        assert!(s.get("nodes_visited").is_none());
        assert!(s.get("walk_elapsed_ms").is_none());
        let (mut content, mut s) = payload("s000000d3", OLD);
        s["nodes_visited"] = json!(261);
        apply(
            &opts(json!({"verbose": true})),
            &ctx(7017),
            &mut content,
            &mut s,
        );
        assert_eq!(s["nodes_visited"], 261);
    }

    #[test]
    fn degraded_snapshots_keep_background_input() {
        let (mut content, mut s) = payload("s000000e1", OLD);
        s["degraded"] = json!(true);
        apply(&opts(json!({})), &ctx(7007), &mut content, &mut s);
        assert!(s.get("background_input").is_some());
        let (mut content, mut s) = payload("s000000e2", OLD);
        apply(
            &opts(json!({"verbose": true})),
            &ctx(7008),
            &mut content,
            &mut s,
        );
        assert!(s.get("background_input").is_some());
        assert!(s.get("_note").is_some());
    }
}
