// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

fn main() {
    // ScreenCaptureKit's Swift bridge loads libswift_Concurrency through
    // @rpath, and link arguments of a dependency do not reach this crate's
    // unit test executable.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rustc-link-arg=-Wl,-rpath,/usr/lib/swift");
    }
}
