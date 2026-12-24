// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! macOS Accessibility (AX) API bindings and tree walker.
//!
//! # AX element indexing
//! Every *actionable* element in the tree is assigned an `element_index` (0-based,
//! depth-first). The index is stable within a single `get_window_state` snapshot
//! and is passed to `click`, `type_text`, etc. to identify the target element
//! without requiring pixel coordinates.
//!
//! # Tree format (treeMarkdown)
//! ```text
//!   - [0] AXButton "OK" [actions=[press]]
//!     - AXStaticText = "OK"
//!   - [1] AXTextField "Name" [value="John"]
//! ```
//! - Indexed elements: `- [N] AXRole "Title" [key=val ...]`
//! - Non-indexed (no actions, not interesting): `- AXRole = "value"`
//! - 2-space indent per depth level

pub mod actions;
pub(crate) mod batch;
pub mod bindings;
pub mod enablement;
pub mod exact_target;
pub mod launch;
pub(crate) mod list_rows;
pub(crate) mod main_thread;
pub(crate) mod menu_reads;
pub(crate) mod popup_host;
pub mod responsiveness;
pub mod reveal_scroll;
pub mod snapshot;
pub mod tree;
pub(crate) mod web_effect;
pub(crate) mod web_popup;
pub mod window_scope;

pub use snapshot::Snapshots;
pub use tree::{
    walk_tree, walk_tree_bounded, AXNode, TreeWalkResult, DEFAULT_MAX_DEPTH, DEFAULT_MAX_ELEMENTS,
};
pub use window_scope::WindowScope;
