// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Native AT-SPI access over D-Bus via the `atspi` crate (zbus).
//!
//! Replaces the previous `python3 -c "import pyatspi; ..."` subprocess bridge:
//! no Python, `pyatspi`, or GObject-introspection typelibs are needed at
//! runtime. The zbus calls are async, so each public entry point drives a
//! small shared Tokio runtime via `block_on` (callers already invoke these
//! from `tokio::task::spawn_blocking`, so blocking here is safe).
//!
//! Element indices match the rendered snapshot: a depth-first,
//! pre-order traversal of the target application's windows, numbering the
//! nodes accepted by the shared [`is_indexable`] capability predicate.
//! Index-addressed fallbacks count in that same
//! ordered set.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use atspi::proxy::accessible::AccessibleProxy;
use atspi::proxy::action::ActionProxy;
use atspi::proxy::component::ComponentProxy;
use atspi::proxy::proxy_ext::ProxyExt;
use atspi::proxy::selection::SelectionProxy;
use atspi::proxy::text::TextProxy;
use atspi::proxy::value::ValueProxy;
use atspi::{CoordType, Interface, State, StateSet};
use atspi_connection::AccessibilityConnection;
use futures_util::StreamExt;

use super::{AtspiIdentity, AtspiNode};
use crate::session_bus::{runtime, Signals};
use crate::snapshot_queries::ReadAhead;
use crate::type_text_readback::{
    readback_text_range, READBACK_POLL_INTERVAL, READBACK_SETTLE_BUDGET,
};
use cua_driver_core::accessibility::Node;
use cua_driver_core::typed_text::{poll_readback, ReadbackValue, ReadbackVerdict};
use cua_driver_core::{
    accessibility::walk::{anonymous_wrapper, child_depths, ParentChain},
    walk_budget::RowBudget,
};

pub mod hit;
pub(crate) mod hit_test;

use crate::atspi_bounds::{
    collapsed_x11_window_origin, is_collapsed_screen_origin, rebase_renderer_window_offset,
    resolve_collapsed_x11_screen_extents, X11WindowFallback,
};

mod action;
mod app;
mod connection;
mod editable;
mod focus;
mod geometry;
mod hold;
mod menu;
mod node;
mod option;
mod point;
mod readback;
mod render;
mod scope;
mod scroll;
mod value;
mod wake;
mod walk;
mod window;

pub use action::*;
use app::*;
pub use connection::*;
pub use editable::*;
pub(crate) use focus::*;
pub(crate) use geometry::*;
pub(crate) use hold::*;
pub(crate) use menu::*;
pub use node::*;
pub use option::*;
pub(crate) use point::*;
pub(crate) use readback::*;
pub(crate) use render::*;
pub(crate) use scope::*;
pub(crate) use scroll::*;
pub(crate) use value::*;
use wake::*;
pub(crate) use walk::*;
pub use window::*;
