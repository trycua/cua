// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Entrypoint for the standalone `cua` CLI binary.

fn main() {
    let _ = cua_cloud_cli::client::default_crypto_provider().install_default();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap_or_else(|e| {
            eprintln!("error: failed to initialize async runtime: {e}");
            std::process::exit(cua_cloud_cli::error::exit_code::FAILURE);
        });

    let code = runtime.block_on(cua_cloud_cli::run());
    std::process::exit(code);
}
