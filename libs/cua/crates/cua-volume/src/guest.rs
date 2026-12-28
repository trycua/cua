// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The host's end of a Space's guest mount.
//!
//! [`GuestServers`] serves one Space's view of the volume (a [`Vfs`] for the
//! Space's principal, or for the agent running in it) in both shapes a guest
//! mounts: the NFSv3 server (macOS and Windows guests, feature `nfs`) and the
//! file operations protocol ([`crate::remote`], Linux guests). cua-spacesd
//! relays the guest's connections as tunnel streams naming the target `nfs`
//! or `fs`; [`GuestServers::dial`] answers them. Every stream is a
//! connection of its own between two ends this process holds: there is no
//! port another program on the host could reach the Space's view through.

use std::sync::{Arc, Mutex};

use tokio::net::TcpStream;
use tokio::task::JoinSet;

use crate::Result;
use crate::vfs::{FsOps, Vfs};

/// What a guest's stream can be connected to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuestTarget {
    /// The file operations protocol ([`crate::remote`]).
    Fs,
    /// The NFSv3 server.
    #[cfg(feature = "nfs")]
    Nfs,
}

/// The servers of one Space's view.
pub struct GuestServers {
    vfs: Arc<Vfs>,
    fs_streams: Mutex<JoinSet<()>>,
    #[cfg(feature = "nfs")]
    nfs: crate::nfs::NfsServer,
}

impl std::fmt::Debug for GuestServers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GuestServers")
            .field("vfs", &self.vfs)
            .finish()
    }
}

impl GuestServers {
    /// Serves `vfs` for a guest.
    pub async fn start(vfs: Arc<Vfs>) -> Result<GuestServers> {
        Ok(GuestServers {
            #[cfg(feature = "nfs")]
            nfs: crate::nfs::NfsServer::start_for_guest(vfs.clone()).await?,
            vfs,
            fs_streams: Mutex::default(),
        })
    }

    /// The Space's view.
    pub fn vfs(&self) -> &Arc<Vfs> {
        &self.vfs
    }

    /// What a stream to `target` (`nfs` or `fs`) reaches.
    pub fn target(&self, target: &str) -> Option<GuestTarget> {
        match target {
            "fs" => Some(GuestTarget::Fs),
            #[cfg(feature = "nfs")]
            "nfs" => Some(GuestTarget::Nfs),
            _ => None,
        }
    }

    /// A new stream to `target`.
    pub async fn dial(&self, target: &str) -> std::io::Result<TcpStream> {
        match self.target(target) {
            Some(GuestTarget::Fs) => {
                let (guest, host) = crate::loopback::pair().await?;
                let ops: Arc<dyn FsOps> = self.vfs.clone();
                let mut streams = self.fs_streams.lock().unwrap();
                while streams.try_join_next().is_some() {}
                streams.spawn(async move {
                    let _ = crate::remote::serve(host, ops).await;
                });
                Ok(guest)
            }
            #[cfg(feature = "nfs")]
            Some(GuestTarget::Nfs) => self.nfs.connect().await,
            None => Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("no volume server {target:?}"),
            )),
        }
    }

    /// A dial function for [`cua_hotspot::peer::serve_egress`]: the guest's
    /// streams name a target, never an address.
    pub fn dialer(
        self: &Arc<Self>,
    ) -> impl Fn(
        String,
        u16,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = std::io::Result<TcpStream>> + Send>,
    > + Send
    + Sync
    + 'static {
        let me = self.clone();
        move |target: String, _port: u16| {
            let me = me.clone();
            Box::pin(async move { me.dial(&target).await })
        }
    }

    /// Lands pending writes and stops serving.
    pub async fn stop(self) -> Result<()> {
        #[cfg(feature = "nfs")]
        return self.nfs.stop().await;
        #[cfg(not(feature = "nfs"))]
        self.vfs.flush_all().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::ROOT;
    use crate::{Context, Drive};

    #[tokio::test]
    async fn guests_reach_only_named_targets() {
        let dir = tempfile::tempdir().unwrap();
        let drive = Drive::open_local(dir.path());
        drive
            .grant_migrated("space:local-lab", "public/", crate::acl::Mode::Read, "test")
            .unwrap();
        let vfs = Vfs::new(
            &drive,
            Context::space("local:lab"),
            None,
            None,
            &dir.path().join("m"),
        )
        .unwrap();
        let g = Arc::new(GuestServers::start(vfs).await.unwrap());
        let dial = g.dialer();
        assert!(dial("127.0.0.1".into(), 22).await.is_err());
        let s = dial("fs".into(), 0).await.unwrap();
        let fs = crate::remote::RemoteFs::new(s);
        let names: Vec<String> = fs
            .readdir(ROOT)
            .await
            .unwrap()
            .into_iter()
            .map(|x| x.0)
            .collect();
        assert_eq!(names, ["public", "spaces"]);
        #[cfg(feature = "nfs")]
        {
            use crate::nfs_gate::testing::{getattr, mount};
            let mut s = dial("nfs".into(), 0).await.unwrap();
            // As the guest's own user, which is nobody on this machine.
            let guest = Some(4_000_000);
            let root = mount(&mut s, guest, "/cua-volume-ab").await.unwrap();
            assert_eq!(getattr(&mut s, guest, &root).await, Some(0));
        }
    }

    /// A stream has no port to connect to a second time, and ends with the
    /// servers.
    #[tokio::test]
    async fn nothing_listens_for_a_guests_streams() {
        let dir = tempfile::tempdir().unwrap();
        let drive = Drive::open_local(dir.path());
        let ctx = Context::space("local:lab");
        let vfs = Vfs::new(&drive, ctx, None, None, &dir.path().join("m")).unwrap();
        let g = GuestServers::start(vfs).await.unwrap();
        let mut streams = vec![g.dial("fs").await.unwrap()];
        #[cfg(feature = "nfs")]
        streams.push(g.dial("nfs").await.unwrap());
        for s in &streams {
            assert!(TcpStream::connect(s.peer_addr().unwrap()).await.is_err());
        }
        g.stop().await.unwrap();
        for s in &mut streams {
            let got = tokio::io::AsyncReadExt::read(s, &mut [0u8; 1]).await;
            assert!(matches!(got, Ok(0) | Err(_)), "{got:?}");
        }
    }
}
