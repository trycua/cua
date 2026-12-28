// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Serves a cua home's drive to this machine's NFS client and prints the
//! command that mounts it (manual testing, Unix only).
//!
//!   CUA_HOME=<throwaway> cargo run --example nfs_serve --features s3,nfs

#[cfg(unix)]
mod imp {
    use std::sync::Arc;

    #[tokio::main]
    pub async fn main() {
        let home = std::path::PathBuf::from(std::env::var("CUA_HOME").expect("set CUA_HOME"));
        let drive = cua_volume::Drive::open_local(&home);
        let vfs = cua_volume::vfs::Vfs::new(
            &drive,
            cua_volume::Context::user(),
            None,
            None,
            &home.join("drive"),
        )
        .expect("vfs");
        let key = cua_volume::nfs::HandleKey::new();
        let server = cua_volume::nfs::NfsServer::start_host(vfs, &home, key)
            .await
            .expect("nfs");
        let (options, source) = server.mount_args().expect("a host server");
        println!("mount_nfs -o '{options}' '{source}' <folder>");
        tokio::signal::ctrl_c().await.ok();
        let _ = Arc::new(());
        server.stop().await.expect("stop");
    }
}

#[cfg(unix)]
fn main() {
    imp::main();
}

#[cfg(not(unix))]
fn main() {
    eprintln!("nfs_serve runs on Unix only (the host NFS server uses a UNIX socket)");
    std::process::exit(1);
}
