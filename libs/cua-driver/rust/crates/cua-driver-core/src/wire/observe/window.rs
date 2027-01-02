// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The answer of `get_window_state`: its parts, in the order hosts of each OS
//! rely on.

use super::{append_overlay_note, preamble, walk, PAGE_PENDING};
use crate::{
    accessibility::{Frame, TreeText},
    engine::observe::{
        place,
        window::{ImageSize, Walked, WindowImage, WindowView},
    },
    observations::SnapshotUpdate,
    os::{
        backing_scale, Extent, FocusProbe, RawTree, Refusal, TreeRows, TreeScope, TreeSource,
        WindowFacts, WindowTarget,
    },
    protocol::Content,
    walk_budget::{WalkOutcome, WalkStop},
    window_state_view,
};
use cua_driver_contract::Platform;
use serde_json::{json, Value};
use std::time::Duration;

/// The tree of a walk that never returned.
pub(crate) fn silent_tree<S>(
    platform: Platform,
    window: u64,
    timeout_ms: u64,
    waited: Duration,
) -> RawTree<S> {
    let (stop, source) = match platform {
        Platform::Macos => (
            WalkStop::AppUnresponsive,
            TreeSource::App {
                scope: TreeScope::Unresolved {
                    windows: 0,
                    error: None,
                    seen: None,
                },
                launch_wait: Duration::ZERO,
            },
        ),
        Platform::Windows => (
            WalkStop::Timeout,
            TreeSource::Window {
                barred: None,
                legacy: false,
                occluded: false,
            },
        ),
        Platform::Linux => (WalkStop::Timeout, TreeSource::Process(Default::default())),
    };
    RawTree {
        nodes: TreeRows::fixed(Vec::new(), None),
        snapshot: None,
        text: TreeText::unanswered(window),
        walk: WalkOutcome {
            stop: Some(stop),
            ..WalkOutcome::timed_out(timeout_ms, waited)
        },
        complete: false,
        page_pending: false,
        source,
    }
}

/// What follows the parts.
pub(crate) fn closing(
    display_only: bool,
    structured: &mut Value,
    timings: impl FnOnce(&mut Value),
) {
    timings(structured);
    crate::element_frame::publish_window_coordinate_frame(structured);
    if display_only {
        window_state_view::mark_display_only(structured);
    }
}

/// A response being written. macOS puts the image before the text, the others
/// after it; hosts rely on both.
pub(crate) struct ResponseParts<'a> {
    pub platform: Platform,
    pub window: WindowTarget,
    pub content: Vec<Content>,
    pub structured: &'a mut Value,
}

impl ResponseParts<'_> {
    /// Write the tree and the text part that names the window. The rows are
    /// returned for the focus probe. A `text_only` answer drops the structured
    /// rows, so they are not built, except on Linux, where they say which rows
    /// the text shows and where those are.
    pub fn tree<S>(
        &mut self,
        walked: Option<Walked<S>>,
        snapshot: Option<u32>,
        query: Option<&str>,
        mut image: Option<&mut WindowImage>,
        facts: Option<&WindowFacts>,
        text_only: bool,
    ) -> Option<FocusProbe> {
        let (pid, window_id) = self.window.key();
        let mut summary = format!("window_id={window_id} pid={pid}");
        let size = image.as_ref().map(|image| image.size);
        if self.platform == Platform::Macos {
            self.content
                .extend(image.as_mut().and_then(|image| image.output.content.take()));
            if let Some(ImageSize {
                delivered: (w, h), ..
            }) = size
            {
                summary.push_str(&format!(" size={w}x{h}"));
            }
        }
        let Some(walked) = walked else {
            // macOS names the window for a screenshot-only read too.
            if self.platform == Platform::Macos {
                self.content.push(Content::text(summary));
            }
            return None;
        };
        walk(&walked, facts, self.structured);
        let mut tree = walked.tree;
        let (mut markdown, visible) = std::mem::take(&mut tree.text).into_parts();
        let text_only = text_only && !matches!(tree.source, TreeSource::Process(_));
        let (mut rows, focus) = (tree.nodes.project)(snapshot, query, visible.as_ref(), text_only);
        if !walked.bound {
            // The rows may be of another window of the app.
            rows.observations = None;
        }
        let shown = image.as_ref().and_then(|image| match &image.extent {
            Extent::At(frame) => {
                let mut sides = frame.sides();
                if let Some(r) = image.region {
                    let (w, h) = image.size.original;
                    let (sx, sy) = (sides[2] / f64::from(w), sides[3] / f64::from(h));
                    sides = [
                        sides[0] + r.x * sx,
                        sides[1] + r.y * sy,
                        r.width * sx,
                        r.height * sy,
                    ];
                }
                Some((sides, image.size.delivered))
            }
            _ => None,
        });
        if place::rows(&mut rows, &mut markdown, &mut tree.source, shown, facts) {
            self.structured["tree_markdown_bounds"] =
                json!("center_x,center_y wxh in window screenshot pixels");
        }
        let preamble = preamble(&tree.walk, &tree.source, walked.shortfall.as_ref());
        summary.push_str(&format!(" elements={}{preamble}", rows.total));
        summary.push_str(&markdown);
        self.content.push(Content::text(summary));
        if tree.page_pending {
            self.structured["web_content_pending"] = json!(PAGE_PENDING);
            self.content.push(Content::text(PAGE_PENDING));
        }
        rows.publish(self.structured, self.platform, markdown, tree.complete);
        Some(focus)
    }

    /// Write what the read did to earlier snapshots, and its image or why
    /// there is none.
    pub fn frame(
        &mut self,
        update: SnapshotUpdate,
        image: Option<WindowImage>,
        failure: Option<&Refusal>,
        view: &WindowView,
    ) {
        let mut failure_note = None;
        if let Some(failure) = failure {
            self.structured["screenshot_frame_valid"] = json!(false);
            self.structured["screenshot_error"] = failure.fields();
            let note = format!("Screenshot unavailable: {failure}");
            failure_note = Some(Content::text(note));
        }
        if self.platform == Platform::Macos {
            self.content.extend(failure_note.take());
        }
        update.append(&mut self.content, self.structured);
        self.content.extend(failure_note);
        let Some(mut image) = image else { return };
        if self.platform != Platform::Macos {
            let (pid, window_id) = self.window.key();
            if let Some(content) = image.output.content.take() {
                self.content.push(content);
            } else if let Some(path) = &image.output.file {
                let (w, h) = image.size.delivered;
                self.content.push(Content::text(format!(
                    "window_id={window_id} pid={pid} size={w}x{h} screenshot written to {path}"
                )));
            }
        }
        if let Some(report) = image.overlay.take() {
            self.structured["agent_overlay_capture"] = json!(report);
            let mut note = String::new();
            append_overlay_note(&mut note, &report);
            let note = note.trim_start_matches("; ");
            if !note.is_empty() {
                self.content.push(Content::text(note));
            }
        }
        image.publish(self.platform, self.structured, view);
    }
}

impl WindowImage {
    fn publish(self, platform: Platform, structured: &mut Value, view: &WindowView) {
        let ImageSize {
            delivered: (w, h),
            original,
        } = self.size;
        structured["screenshot_width"] = json!(w);
        structured["screenshot_height"] = json!(h);
        structured["screenshot_frame_valid"] = json!(self.extent != Extent::Unmatched);
        structured["screenshot_mime_type"] = json!(self.encoding.mime_type());
        crate::element_frame::publish_frame_dimensions(structured, (w, h), original);
        if let Some(region) = self.region {
            structured["screenshot_region"] = json!(region);
            structured["frame_scale"] = json!(f64::from(w) / region.width);
        }
        if !view.observation_only {
            crate::element_frame::publish_coordinate_space(structured, w, h);
        }
        if let Some(id) = self.output.capture_id {
            structured["capture_id"] = Value::String(id);
        }
        if let Some(path) = self.output.file {
            structured["screenshot_file_path"] = Value::String(path);
        }
        if self.composited {
            structured["screenshot_composited"] = json!(true);
        }
        if let (Platform::Macos, Extent::At(frame)) = (platform, &self.extent) {
            let [_, _, width, height] = Frame::sides(frame);
            if let Ok(scale) = backing_scale((width, height), original) {
                structured["screenshot_scale"] = json!(scale);
            }
        }
    }
}

/// A screenshot-only refresh retains the current tree. A replacement
/// reports exactly the revisions that lost their element tokens.
impl SnapshotUpdate {
    fn append(self, content: &mut Vec<Content>, structured: &mut Value) {
        use crate::element_token::format_snapshot_id;
        if let Some(id) = self.id.filter(|_| self.refreshed) {
            let sid = format_snapshot_id(id);
            content.push(Content::text(format!(
                "Screenshot only: snapshot {sid} keeps its rows, and its element_tokens ({sid}:N) \
                 stay valid."
            )));
            structured["snapshot_id"] = json!(sid);
            structured["screenshot_refreshed_snapshot"] = json!(true);
        }
        let ids: Vec<_> = self
            .invalidated
            .into_iter()
            .map(format_snapshot_id)
            .collect();
        if !ids.is_empty() {
            content.push(Content::text(format!(
                "Invalidated snapshots {}: their element_tokens are stale.",
                ids.join(", ")
            )));
            structured["invalidated_snapshot_ids"] = json!(ids);
        }
    }
}

pub(crate) fn window_response<S: crate::observations::SnapshotPayload>(
    data: crate::engine::observe::window::WindowObservation,
    rows: &crate::observations::Observations<S>,
) -> crate::protocol::ToolResult {
    use crate::{
        background_input::{background_input_capability_report, ExactWindowTarget},
        engine::observe::window::WindowObservation,
        window_state_view::ViewContext,
        wire,
    };
    let WindowObservation {
        platform,
        window,
        walked,
        mut image,
        facts,
        background,
        timings,
        attempts,
        encode,
        view,
        update,
        failure,
    } = data;
    let (pid, window_id) = window.key();
    let pictured = image.is_some();
    let mut structured = json!({"window_id": window_id, "pid": pid});
    let mut notes = Vec::new();
    if let Some(facts) = &facts {
        wire::window_facts(window.pid.0, facts, &mut structured, &mut notes);
    }
    let shown = match image.as_ref().map(|image| &image.extent) {
        Some(Extent::At(frame)) => Some(frame),
        _ => facts.as_ref().and_then(|facts| facts.frame.as_ref()),
    };
    if let Some(frame) = shown {
        structured["window_bounds"] = wire::frame(frame);
    }
    let mut parts = wire::ResponseParts {
        platform,
        window,
        content: Vec::new(),
        structured: &mut structured,
    };
    let mut walked = walked;
    if let (Some(id), Some(walked)) = (update.id, &mut walked) {
        rows.name_rows(id, std::mem::take(&mut walked.tree.nodes.names));
    }
    let nodes = parts.tree(
        walked,
        update.id,
        view.key.query.as_deref(),
        image.as_mut(),
        facts.as_ref(),
        !view.observation_only && view.options.text_only(),
    );
    parts.frame(update, image, failure.as_ref(), &view);
    parts.content.extend(notes.into_iter().map(Content::text));
    let mut content = parts.content;
    if let Some((facts, keyboard)) = background {
        let target = ExactWindowTarget {
            pid: pid as u32,
            window_id,
        };
        structured["background_input"] =
            background_input_capability_report(target, &facts, keyboard, Some(pictured));
    }
    let attempts = attempts.map(|attempts| (attempts, failure.as_ref()));
    wire::closing(view.display_only, &mut structured, |structured| {
        timings.publish(window, encode, attempts, structured)
    });
    if !view.observation_only {
        let focused = || nodes.as_ref()?();
        window_state_view::apply(
            rows,
            &view.options,
            &ViewContext {
                pid,
                window_id,
                key: view.key,
                focus_probe: Some(&focused),
            },
            &mut content,
            &mut structured,
        );
    }
    crate::engine::observe::response(content, structured)
}
