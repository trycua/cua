// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

mod electron;
mod listeners;
pub mod platform;

pub(crate) use electron::execute_main;
pub use electron::is_electron;
pub use platform::MacOsBrowserPlatform;
