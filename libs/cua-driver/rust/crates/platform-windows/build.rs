// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-env-changed=CUA_DRIVER_SHELL_HELPER");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let image = match env::var_os("CUA_DRIVER_SHELL_HELPER") {
        // Source-only builds retain standalone re-exec. SDK packagers supply
        // the final (in releases, already signed) image from the same build.
        None => Vec::new(),
        Some(path) => {
            let path = PathBuf::from(path);
            assert!(
                path.is_absolute(),
                "CUA_DRIVER_SHELL_HELPER must be absolute"
            );
            println!("cargo:rerun-if-changed={}", path.display());
            let bytes = fs::read(path).expect("read built cua-driver-shell-launch.exe");
            let machine: u16 = match env::var("CARGO_CFG_TARGET_ARCH").unwrap().as_str() {
                "aarch64" => 0xaa64,
                "x86_64" => 0x8664,
                arch => panic!("unsupported Windows shell helper target {arch}"),
            };
            let marker = concat!("CUA-SHELL-LAUNCH/1/", env!("CARGO_PKG_VERSION"), "/").as_bytes();
            let pe = bytes
                .get(0x3c..0x40)
                .and_then(|s| s.try_into().ok())
                .map(u32::from_le_bytes)
                .map(|n| n as usize);
            assert!(
                bytes.starts_with(b"MZ")
                    && pe.and_then(|n| bytes.get(n..)).is_some_and(|header| {
                        header.starts_with(b"PE\0\0")
                            && header.get(4..6) == Some(&machine.to_le_bytes()[..])
                    })
                    && bytes.windows(marker.len()).any(|window| window == marker),
                "wrong Windows shell helper image, architecture, protocol or version"
            );
            bytes
        }
    };
    fs::write(
        PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("shell-launch.exe"),
        image,
    )
    .expect("stage immutable shell helper for inclusion in the Driver");
}
