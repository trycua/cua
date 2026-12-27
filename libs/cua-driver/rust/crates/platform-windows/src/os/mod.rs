// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The native steps behind [`cua_driver_core::os_backend::OsBackend`]. Each
//! asks the desktop one thing and returns what it said; the order of the
//! steps, their state and the answer a client reads belong to core.

mod apps;
pub(crate) mod backend;
mod click;
mod dialog;
mod drag;
mod frame;
mod front;
mod hover;
mod key;
mod launch;
mod menu;
pub(crate) mod observe;
pub(crate) mod permissions;
mod process;
mod report;
mod screen;
mod scroll;
pub(crate) mod target;
mod text;
mod value;
mod windows;
