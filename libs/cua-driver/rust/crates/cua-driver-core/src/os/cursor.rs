// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_contract::SetAgentCursorInput;
pub enum CursorCommand {
    Set(Box<SetAgentCursorInput>),
    Get(String),
}

/// What a cursor control changed or found.
#[derive(Clone, Debug, PartialEq)]
pub enum CursorAnswer {
    Updated {
        session: String,
        label: Option<bool>,
        enabled: Option<bool>,
    },
    State {
        session: String,
        enabled: bool,
        label: bool,
        position: Option<(f64, f64)>,
    },
}
