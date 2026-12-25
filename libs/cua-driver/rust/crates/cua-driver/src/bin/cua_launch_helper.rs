// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Minimal unprivileged helper binary for macOS `launch_app`.
//!
//! Performs the LaunchServices call in a short-lived process carrying only the
//! target launch environment and its own code-signing identifier
//! (`com.trycua.driver.launch-helper`), rather than re-executing the main
//! `cua-driver` executable.

#[cfg(target_os = "macos")]
fn main() {
    std::process::exit(platform_macos::apps::launch_helper::run_launch_helper(
        &mut std::io::stdin().lock(),
    ));
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("cua-launch-helper: macOS-only");
    std::process::exit(1);
}
