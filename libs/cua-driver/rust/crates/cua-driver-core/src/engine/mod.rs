// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The tool workflows. Each is a function over an
//! [`OsBackend`](crate::os_backend::OsBackend): it parses the call, composes
//! native steps and hands typed values to [`crate::wire`]. No workflow keeps
//! state between calls.

pub(crate) mod act;
pub(crate) mod activate;
pub(crate) mod apps;
pub(crate) mod extra;
pub(crate) mod frame;
pub(crate) mod launch;
pub(crate) mod observe;
pub(crate) mod windows;
