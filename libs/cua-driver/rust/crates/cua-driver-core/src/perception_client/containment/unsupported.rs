// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Fallback for targets with no perception worker containment: the launch fails
//! rather than running an unconstrained worker.

use std::path::Path;
use std::process::ExitStatus;

use cua_driver_contract::VisualParseError;

use super::{unsupported_error, ContainedChild, ContainmentLimits};

pub(super) struct Guard;

impl Guard {
    pub(super) fn note_reaped(&mut self) {}

    pub(super) fn resource_limited(&self, _status: &ExitStatus) -> bool {
        false
    }
}

pub(super) fn spawn(
    _executable: &Path,
    _args: &[String],
    _working_directory: &Path,
    _limits: &ContainmentLimits,
) -> Result<ContainedChild, VisualParseError> {
    Err(unsupported_error(
        "this platform cannot contain the perception worker, so it will not be launched",
    ))
}
