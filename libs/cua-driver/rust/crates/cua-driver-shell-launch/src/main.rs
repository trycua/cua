// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

#[cfg(windows)]
fn main() {
    // Do not resolve shell-handler dependencies in the caller's CWD or PATH.
    use windows::Win32::System::LibraryLoader::{
        SetDefaultDllDirectories, LOAD_LIBRARY_SEARCH_SYSTEM32,
    };
    if let Err(error) = unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32) } {
        println!("error could not secure the launch helper DLL search: {error}");
        std::process::exit(1);
    }
    // Also identifies the private protocol/version to the SDK packager. This
    // is a build consistency check; only the image from the trusted build is embedded.
    let code =
        cua_driver_shell_launch::run_shell_launch_helper_if_requested().unwrap_or_else(|| {
            eprintln!(concat!(
                "CUA-SHELL-LAUNCH/1/",
                env!("CARGO_PKG_VERSION"),
                "/"
            ));
            2
        });
    std::process::exit(code);
}

#[cfg(not(windows))]
fn main() {}
