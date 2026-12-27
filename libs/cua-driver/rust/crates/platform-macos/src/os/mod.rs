// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The native steps behind [`cua_driver_core::os_backend::OsBackend`]. Each
//! asks the desktop one thing and returns what it said; the order of the
//! steps, their state and the answer a client reads belong to core.

pub(crate) mod frame;
pub(crate) mod front;
pub(crate) mod launch;
pub(crate) mod observe;
pub(crate) mod process;
pub(crate) mod screen;
pub(crate) mod windows;
