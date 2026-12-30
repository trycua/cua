// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_core::daemon::{send_request, DaemonRequest};

/// The request that stops a daemon only while `expected_pid` serves.
pub fn shutdown_if_pid(expected_pid: u32) -> DaemonRequest {
    DaemonRequest {
        args: Some(serde_json::json!({"expected_pid": expected_pid})),
        ..DaemonRequest::new("shutdown_if_pid")
    }
}

pub fn run_pid_bound_stop_cmd(socket_path: &str, expected_pid: u32) {
    let error = match send_request(socket_path, &shutdown_if_pid(expected_pid)) {
        Ok(response) if response.ok => return crate::serve::wait_for_release(socket_path),
        Ok(response) => response
            .error
            .unwrap_or_else(|| "daemon shutdown request failed".to_owned()),
        Err(error) => error.to_string(),
    };
    eprintln!("stop: {error}");
    crate::cli::exit(1);
}
