// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What the value of a field, read before and after typing, proves about the
//! typed text, and whether any of it may be typed again. Adapters read the
//! value and send the keys.

mod probe;
mod progress;
mod readback;
mod tail;

pub(crate) use probe::*;
pub use progress::*;
pub use readback::*;
pub use tail::*;
