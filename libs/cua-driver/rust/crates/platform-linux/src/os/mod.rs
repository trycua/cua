// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The native steps behind [`cua_driver_core::os_backend::OsBackend`]. Each
//! asks the desktop one thing, or sends it one input, and returns what it
//! said; the order of the steps, their state and the answer a client reads
//! belong to core.

mod apps;
pub(crate) mod backend;
mod budget;
mod click;
pub(crate) mod cursor;
mod drag;
pub(crate) mod element;
mod frame;
mod hover;
mod key;
mod launch;
mod menu;
pub(crate) mod observe;
mod parallel_drag;
mod permissions;
mod permissions_report;
mod process;
pub(crate) mod reach;
pub(crate) mod refuse;
mod screen;
mod scroll;
mod sent;
mod text;
mod value;
mod windows;
mod wm_chord;
