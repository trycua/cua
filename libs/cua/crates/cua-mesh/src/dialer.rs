// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! [`Dialer`]: "reach machine X on relay R over the mesh", for any client
//! (Spaces, the cluster coordinator, the SDK).
//!
//! It runs one client node on the relay's mesh and keeps one loopback
//! forward per machine. A machine of a static-token relay is paired first
//! with the machine's env token (only a proof leaves this process). The
//! caller then talks to `http://<Route::local>` exactly as it would to the
//! machine's spacesd, sending [`Route::session`] (when set) as the
//! `x-cua-mesh-session` header so the machine vouches for this device.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::{AuthProvider, Error, Forward, MEDIA_UDP_PORT, Mesh, MeshConfig, NodeKind, Result};

/// The spacesd service on a machine.
pub const SPACESD_SERVICE: &str = "spacesd";
/// The request header carrying a forward's session key.
pub const SESSION_HEADER: &str = "x-cua-mesh-session";

/// Where to reach one machine.
#[derive(Clone)]
pub struct Route {
    /// Loopback address (TCP for spacesd; UDP on the same port reaches the
    /// machine's QUIC media port when it was free).
    pub local: SocketAddr,
    /// Send as [`SESSION_HEADER`] on every request (account relays).
    pub session: Option<String>,
    /// The machine's node key.
    pub peer: crate::PublicKey,
}

impl std::fmt::Debug for Route {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The session key is a credential: only whether there is one.
        f.debug_struct("Route")
            .field("local", &self.local)
            .field("session", &self.session.as_ref().map(|_| "<redacted>"))
            .field("peer", &self.peer)
            .finish()
    }
}

struct Entry {
    forward: Arc<Forward>,
    route: Route,
}

/// A client node on one relay's mesh plus its forwards.
pub struct Dialer {
    mesh: Mesh,
    forwards: tokio::sync::Mutex<HashMap<String, Entry>>,
}

impl std::fmt::Debug for Dialer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Dialer").field("mesh", &self.mesh).finish()
    }
}

impl Drop for Dialer {
    fn drop(&mut self) {
        self.mesh.shutdown();
    }
}

impl Dialer {
    /// Joins `relay`'s mesh as a client with `auth` (account relays: the
    /// account token and device session headers; static relays: none).
    /// `identity`: a persistent node identity file, or `None` for a
    /// short-lived node the relay forgets on disconnect.
    pub async fn start(
        relay: &str,
        auth: AuthProvider,
        identity: Option<PathBuf>,
        timeout: Duration,
    ) -> Result<Self> {
        Self::start_with_media_port(relay, auth, identity, timeout, MEDIA_UDP_PORT).await
    }

    /// [`Dialer::start`] for machines that serve their QUIC media on mesh
    /// UDP port `media_udp_port` (`--mesh-udp-port` of their cua-spacesd)
    /// instead of [`MEDIA_UDP_PORT`].
    pub async fn start_with_media_port(
        relay: &str,
        auth: AuthProvider,
        identity: Option<PathBuf>,
        timeout: Duration,
        media_udp_port: u16,
    ) -> Result<Self> {
        let mut cfg = MeshConfig::new(relay.to_owned(), NodeKind::Client, identity, auth);
        cfg.media_udp_port = media_udp_port;
        Self::start_with_config(cfg, timeout).await
    }

    /// [`Dialer::start`] with a prepared node config (tests only, to
    /// speed up reconnects).
    #[doc(hidden)]
    pub async fn start_with_config(cfg: MeshConfig, timeout: Duration) -> Result<Self> {
        let mesh = Mesh::start(cfg).await?;
        if let Err(e) = mesh.wait_ready(timeout).await {
            mesh.shutdown();
            return Err(e);
        }
        Ok(Self {
            mesh,
            forwards: tokio::sync::Mutex::new(HashMap::new()),
        })
    }

    /// The node.
    pub fn mesh(&self) -> &Mesh {
        &self.mesh
    }

    /// The route to `machine_id`, opening a forward on first use. With
    /// `env_token` (a static relay), pairs first when the machine is not in
    /// the map yet.
    pub async fn route(
        &self,
        machine_id: &str,
        env_token: Option<&str>,
        wait: Duration,
    ) -> Result<Route> {
        // The lock is held only to read and write the table, never across
        // a wait: one machine missing from the map, or slow to pair, must
        // not hold up routes to the others.
        if let Some(route) = self.cached(machine_id).await {
            return Ok(route);
        }
        // A static relay's machine is in the map only once paired: pair
        // right away instead of waiting for a map that will not have it.
        let mut peer = match env_token {
            Some(_) => self.mesh.machine(machine_id),
            None => self.mesh.wait_machine_in_map(machine_id, wait).await,
        };
        if peer.is_none()
            && let Some(token) = env_token
        {
            self.mesh.pair(machine_id, token).await?;
            peer = self.mesh.wait_machine(machine_id, wait).await;
        }
        let peer = peer.ok_or_else(|| {
            Error::NotFound(format!(
                "computer {machine_id} is not on the mesh (an older cua-spacesd, offline, or not shared)"
            ))
        })?;
        if peer.version != crate::VERSION {
            return Err(Error::Unsupported(format!(
                "computer {machine_id} speaks mesh v{}, this node v{}",
                peer.version,
                crate::VERSION
            )));
        }
        // The coordinator says it is not connected: say so now, so the
        // caller moves on (or falls back) instead of waiting on a connect
        // that cannot answer.
        if !peer.online {
            return Err(Error::Unreachable(format!(
                "computer {machine_id} is offline"
            )));
        }
        // Account relays: the machine vouches for this device only on
        // requests carrying the forward's key. Static relays: the env token
        // in each request is the credential.
        let session = env_token
            .is_none()
            .then(|| hex::encode(crate::key::os_random::<24>()));
        let forward = Arc::new(
            self.mesh
                .forward(peer.node_key, SPACESD_SERVICE, session.clone())
                .await?,
        );
        let route = Route {
            local: forward.local,
            session,
            peer: peer.node_key,
        };
        let mut forwards = self.forwards.lock().await;
        // Two callers raced to the same machine: the first forward stands
        // (its session may already be in use); this one is dropped.
        if let Some(e) = forwards.get(machine_id)
            && e.route.peer == peer.node_key
        {
            return Ok(e.route.clone());
        }
        forwards.insert(
            machine_id.to_owned(),
            Entry {
                forward,
                route: route.clone(),
            },
        );
        Ok(route)
    }

    async fn cached(&self, machine_id: &str) -> Option<Route> {
        let forwards = self.forwards.lock().await;
        let e = forwards.get(machine_id)?;
        (self.mesh.machine(machine_id).map(|p| p.node_key) == Some(e.route.peer))
            .then(|| e.route.clone())
    }

    /// Drops the forward to `machine_id` (its path stopped answering); its
    /// TCP port refuses when this returns.
    pub async fn forget(&self, machine_id: &str) {
        let e = self.forwards.lock().await.remove(machine_id);
        if let Some(e) = e {
            close(e.forward).await;
        }
    }

    /// Drops every forward and the connections they carry (the process is
    /// short of descriptors); the next [`Dialer::route`] opens a fresh one.
    /// Their TCP ports refuse when it returns. Returns how many there were.
    pub async fn forget_all(&self) -> usize {
        let forwards: Vec<Entry> = self.forwards.lock().await.drain().map(|(_, e)| e).collect();
        let n = forwards.len();
        for e in forwards {
            close(e.forward).await;
        }
        n
    }
}

/// Closes `forward` and waits until its TCP port refuses, when nothing else
/// holds it.
async fn close(forward: Arc<Forward>) {
    if let Ok(forward) = Arc::try_unwrap(forward) {
        forward.close().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_route_never_prints_its_session_key() {
        let r = Route {
            local: "127.0.0.1:1".parse().unwrap(),
            session: Some("s3cret".into()),
            peer: crate::PublicKey([1; 32]),
        };
        assert!(!format!("{r:?}").contains("s3cret"));
    }
}
