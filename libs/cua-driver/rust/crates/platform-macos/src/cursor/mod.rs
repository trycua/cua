// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The agent cursor overlay and system cursor shape reporting.

pub mod overlay;
/// System cursor shape reporting (what the OS draws, not what Cua draws).
pub mod shape;
pub use cursor_overlay::CursorRegistry;
