// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The answer of `get_window_state`: its parts, in the order hosts of each OS
//! rely on.

use super::{append_overlay_note, page_pending, preamble, walk, FrameFailure};
use crate::{
    accessibility::{Frame, Node, Projection},
    engine::observe::{
        place,
        window::{ImageSize, Walked, WindowImage, WindowView},
    },
    observations::SnapshotUpdate,
    os_backend::{
        backing_scale, AxScope, Extent, NativeTree, RawTree, TreeSource, WindowFacts, WindowTarget,
    },
    protocol::Content,
    walk_budget::{WalkOutcome, WalkStop},
    window_state_view,
};
use cua_driver_contract::Platform;
use serde_json::{json, Value};
use std::time::Duration;

struct NoRows;

impl NativeTree for NoRows {
    fn rows(&self) -> Box<dyn Iterator<Item = Node<'_>> + '_> {
        Box::new(std::iter::empty())
    }
}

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
            TreeSource::Ax {
                scope: AxScope::Unresolved {
                    windows: 0,
                    error: None,
                    seen: None,
                },
                launch_wait: Duration::ZERO,
            },
        ),
        Platform::Windows => (
            WalkStop::Timeout,
            TreeSource::Uia {
                barred: None,
                msaa: false,
                occluded: false,
            },
        ),
        Platform::Linux => (WalkStop::Timeout, TreeSource::Atspi(Default::default())),
    };
    RawTree {
        nodes: Box::new(NoRows),
        snapshot: None,
        markdown: super::no_tree(platform, window),
        walk: WalkOutcome {
            stop: Some(stop),
            ..WalkOutcome::timed_out(timeout_ms, waited)
        },
        complete: false,
        page_pending: false,
        source,
    }
}

/// What follows the parts. The macOS error has never described a frame it does
/// not have, and only macOS says how long each step took.
pub(crate) fn closing(
    platform: Platform,
    failed: bool,
    display_only: bool,
    structured: &mut Value,
    timings: impl FnOnce(&mut Value),
) {
    let macos = platform == Platform::Macos;
    if macos {
        timings(structured);
    }
    if !(macos && failed) {
        crate::element_frame::publish_window_coordinate_frame(structured);
        if display_only {
            window_state_view::mark_display_only(structured);
        }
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
    /// returned for the focus probe.
    pub fn tree<S>(
        &mut self,
        walked: Option<Walked<S>>,
        snapshot: Option<u32>,
        query: Option<&str>,
        mut image: Option<&mut WindowImage>,
        facts: Option<&WindowFacts>,
        nothing_read: bool,
    ) -> Option<Box<dyn NativeTree>> {
        let (pid, window_id) = self.window.key();
        let mut summary = format!("window_id={window_id} pid={pid}");
        let size = image.as_ref().map(|image| image.size);
        if self.platform == Platform::Macos {
            self.content
                .extend(image.as_mut().and_then(|image| image.content.take()));
            if let Some(ImageSize {
                delivered: (w, h), ..
            }) = size
            {
                summary.push_str(&format!(" size={w}x{h}"));
            }
        }
        let Some(walked) = walked else {
            // macOS names the window and publishes an empty tree for a
            // screenshot-only read too.
            if self.platform == Platform::Macos && !nothing_read {
                let mut rows = Projection::new([], snapshot, query, "");
                rows.observations = None;
                rows.publish(self.structured, self.platform, String::new(), false);
                self.content.push(Content::text(summary));
            }
            return None;
        };
        walk(self.window, &walked, size.is_some(), facts, self.structured);
        let mut tree = walked.tree;
        let mut markdown = std::mem::take(&mut tree.markdown);
        let mut rows = Projection::new(tree.nodes.rows(), snapshot, query, &markdown);
        if !walked.bound {
            // The rows may be of another window of the app.
            rows.observations = None;
        }
        let shown = image.as_ref().and_then(|image| match &image.extent {
            Extent::At(frame) => Some((frame.sides(), image.size.delivered)),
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
            let note = page_pending(self.platform);
            self.structured["web_content_pending"] = json!(note);
            self.content.push(Content::text(note));
        }
        rows.publish(self.structured, self.platform, markdown, tree.complete);
        Some(tree.nodes)
    }

    /// Write what the read did to earlier snapshots, and its image or why
    /// there is none.
    pub fn frame(
        &mut self,
        update: SnapshotUpdate,
        image: Option<WindowImage>,
        failure: Option<&FrameFailure>,
        view: &WindowView,
    ) {
        let mut failure_note = None;
        if let Some(failure) = failure {
            if self.platform != Platform::Windows {
                self.structured["screenshot_frame_valid"] = json!(false);
            }
            self.structured["screenshot_error"] = failure.error.clone();
            failure_note = failure.note.clone().map(Content::text);
        }
        if self.platform == Platform::Macos {
            self.content.extend(failure_note.take());
        }
        update.append(&mut self.content, self.structured);
        self.content.extend(failure_note);
        let Some(mut image) = image else { return };
        if self.platform != Platform::Macos {
            let (pid, window_id) = self.window.key();
            if let Some(content) = image.content.take() {
                self.content.push(content);
            } else if let Some(path) = &image.file {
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
        if !view.observation_only {
            crate::element_frame::publish_coordinate_space(structured, w, h);
        }
        if let Some(id) = self.capture_id {
            structured["capture_id"] = Value::String(id);
        }
        if let Some(path) = self.file {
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
