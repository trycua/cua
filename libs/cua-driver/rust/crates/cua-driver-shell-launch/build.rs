// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

fn main() {
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        // Restrict implicit imports too, before main can set the dynamic DLL policy.
        println!("cargo:rustc-link-arg-bin=cua-driver-shell-launch=/DEPENDENTLOADFLAG:0x800");
    }
}
