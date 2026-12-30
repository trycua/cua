// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

#[path = "src/app_commands.rs"]
mod app_commands;

fn main() {
    // Declaring the app's commands makes Tauri check them against the
    // capability files, per window; without it every window may call them all.
    let manifest = tauri_build::AppManifest::new().commands(app_commands::APP_COMMANDS);
    tauri_build::try_build(tauri_build::Attributes::new().app_manifest(manifest))
        .expect("failed to run tauri-build");
}
