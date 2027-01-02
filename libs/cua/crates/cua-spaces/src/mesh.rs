// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Relay Spaces over the WireGuard®-based mesh (`cua-mesh`).
//!
//! When a relay coordinates a mesh and the machine is on it (same protocol
//! version), the Space is reached through a loopback forward into the mesh:
//! WireGuard end to end, direct when the two NATs allow it, through the
//! relay as ciphertext otherwise.
//!
//! - `relay:<machine-id>` (an account relay): the machine's mesh endpoint
//!   identifies this device from the relay's network map, so the account
//!   token never goes to the machine; a per-forward session key (sent as a
//!   request header) keeps another local user from borrowing the forward.
//! - A Space added by `<relay>/m/<machine-id>` with its env token (a
//!   self-hosted static relay): this device pairs with the machine by
//!   proving it holds the env token (the machine checks it; the relay only
//!   passes the proof along), then sends the env token inside WireGuard.
//!
//! The mesh is on unless turned off ([`cua_mesh::policy`]): `CUA_MESH`
//! picks the policy, and without it the policy is `prefer`:
//! - `off`: the relay's HTTPS path only, as before the mesh;
//! - `prefer` (default): the mesh when both sides support it, the relay's HTTPS path
//!   otherwise (an older relay or machine, or a mesh that does not answer),
//!   said loudly: a warning in the log, a notice once per relay and computer
//!   to whoever installed one ([`on_fallback`]; the `cua` CLI prints it), and
//!   the Space's [`crate::Space::transport`] and
//!   [`crate::Space::fallback_reason`] for badges;
//! - `require`: the mesh or nothing (a relay that can read sessions is
//!   never used).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cua_mesh::dialer::{Dialer, SESSION_HEADER};
use cua_spacesd_client::{ConnectOptions, SpacesdClient};

use crate::relay::RelayAccount;

/// How relay Spaces use the mesh (`CUA_MESH`, see [`cua_mesh::policy`]).
pub use cua_mesh::policy::Policy as MeshPolicy;

/// The policy for a Space one of your own machines provides (a pool Space,
/// `on="host:<machine>"` or `on="auto"`): the same as every connection now,
/// `CUA_MESH`, else prefer.
pub fn policy_for_provided() -> MeshPolicy {
    MeshPolicy::current()
}

/// The guest environment a host gives a Space it provides on the relay:
/// `CUA_MESH`, read by the Space's own cua-spacesd, so its mesh node runs
/// next to its relay connection ([`policy_for_provided`] as this host sees
/// it: `prefer` unless the host's `CUA_MESH` says otherwise). The client
/// then reaches the Space directly when the two machines can reach each
/// other. Older drivers without a mesh ignore it.
pub fn provided_space_env() -> std::collections::BTreeMap<String, String> {
    std::collections::BTreeMap::from([(
        cua_mesh::policy::ENV.to_owned(),
        policy_for_provided().as_env().to_owned(),
    )])
}

/// How long a new mesh route waits for a direct path before its first call
/// (the call goes relayed if none answers by then, and moves to the direct
/// path as soon as one does).
const WARM: Duration = Duration::from_millis(750);

/// The policy for this process now: `CUA_MESH`, else prefer. Read on every
/// connect, so a change applies to the next connection.
pub fn policy() -> MeshPolicy {
    MeshPolicy::current()
}

/// Which node: the account's (one per relay) or an anonymous one for a
/// static relay.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Key {
    Account(String),
    Static(String),
}

enum Slot {
    Ready {
        dialer: Arc<Dialer>,
        /// Held while the node lives: one persistent identity per home.
        _lock: Option<std::fs::File>,
        /// The account the node connected for (an account node).
        account: Option<String>,
    },
    /// The mesh cannot be used (the relay has none, or refused this
    /// device), and why; checked again after a while (or at once when
    /// another account signs in).
    Unsupported(Instant, String, Option<String>, Duration),
}

use crate::relay::account_changed;

const RECHECK: Duration = Duration::from_secs(600);

/// A transient failure or refusal (not enrolled yet, a key it did not take, or
/// a coordinator timeout) is tried again soon instead of waiting the full
/// unsupported-relay interval.
const RECHECK_RETRY: Duration = Duration::from_secs(5);

/// When to try a node that could not start again.
fn recheck_after(why: &str) -> Duration {
    if why.contains("no mesh coordinator")
        || why.contains("speaks mesh v")
        || why.starts_with("mesh unsupported:")
    {
        RECHECK
    } else {
        RECHECK_RETRY
    }
}

/// Per-runtime mesh nodes, started on first use.
#[derive(Default)]
pub(crate) struct MeshClients {
    nodes: tokio::sync::Mutex<HashMap<Key, Slot>>,
    /// Spaces connected over the mesh, through which node, and whether one
    /// of your own hosts provides the Space (it then prefers the mesh
    /// without `CUA_MESH`, [`policy_for_provided`]).
    routed: std::sync::Mutex<HashMap<String, (Key, bool, u64)>>,
    /// How many nodes each key has had: a Space routed through an earlier
    /// node holds forwards that ended with it.
    generations: std::sync::Mutex<HashMap<Key, u64>>,
    /// Spaces that took the relay's HTTPS path although they prefer the
    /// mesh, because their machine was not on it yet (a Space whose driver
    /// joins a moment after its relay connection): its node, machine id and
    /// when that was last checked. They move to the mesh once it is there.
    fallbacks: std::sync::Mutex<HashMap<String, (Key, String, Instant)>>,
}

/// How often a Space on the relay's HTTPS path that prefers the mesh checks
/// whether its machine joined the mesh (on its next use).
pub(crate) const UPGRADE_CHECK: Duration = Duration::from_secs(2);

/// How a relay Space connects, chosen by [`connect_options`].
pub(crate) enum Route {
    /// Through the mesh: these options reach the machine's spacesd, and the
    /// route they take ([`crate::ChannelRoute::Mesh`]).
    Mesh(Box<ConnectOptions>, crate::ChannelRoute),
    /// The relay's HTTPS path: chosen (`CUA_MESH=off`, `fallback` is
    /// `None`), or fallen back to because the mesh could not be used, and
    /// why (already announced, see [`announce_fallback`]).
    Relay { fallback: Option<String> },
}

/// A relay connection that took the relay's HTTPS path although the mesh
/// was wanted: the relay can read that session in transit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FallbackNotice {
    /// The relay's base URL.
    pub relay: String,
    /// The computer's machine id.
    pub machine: String,
    /// Why the mesh was not used.
    pub reason: String,
}

impl FallbackNotice {
    /// What to tell a person, in plain words: what happened, why, and how
    /// to refuse it.
    pub fn message(&self) -> String {
        format!(
            "warning: computer {} is connected through the relay's HTTPS path ({}), \
             not end to end over the mesh: {}. The relay can read this session \
             in transit. To refuse this path, set CUA_MESH=require.",
            self.machine, self.relay, self.reason
        )
    }
}

/// The log target of the fallback warning, so a program that shows the
/// notice itself ([`on_fallback`]) can keep its log from saying it twice.
pub const FALLBACK_LOG_TARGET: &str = "cua::mesh_fallback";

type NoticeSink = Box<dyn Fn(&FallbackNotice) + Send + Sync>;

static NOTICE_SINK: std::sync::OnceLock<NoticeSink> = std::sync::OnceLock::new();
static NOTICED: std::sync::Mutex<Option<std::collections::HashSet<(String, String)>>> =
    std::sync::Mutex::new(None);

/// Installs what shows a person a fallback to the relay's HTTPS path (the
/// `cua` CLI prints it on stderr). Called once per process; later calls
/// are ignored. Each relay and computer is shown once per process.
pub fn on_fallback(sink: impl Fn(&FallbackNotice) + Send + Sync + 'static) {
    let _ = NOTICE_SINK.set(Box::new(sink));
}

/// Says that a connection to `machine` through `relay` fell back to the
/// relay's HTTPS path, and why: a warning in the log every time, and the
/// installed notice ([`on_fallback`]) the first time for this relay and
/// computer in this process. Returns whether this was the first time.
pub fn announce_fallback(relay: &str, machine: &str, reason: &str) -> bool {
    tracing::warn!(
        target: FALLBACK_LOG_TARGET,
        %machine,
        %relay,
        %reason,
        "using the relay's HTTPS path, not the mesh: the relay can read this session (CUA_MESH=require refuses this)"
    );
    let first = NOTICED
        .lock()
        .expect("noticed")
        .get_or_insert_with(Default::default)
        .insert((relay.to_owned(), machine.to_owned()));
    if first && let Some(sink) = NOTICE_SINK.get() {
        sink(&FallbackNotice {
            relay: relay.to_owned(),
            machine: machine.to_owned(),
            reason: reason.to_owned(),
        });
    }
    first
}

/// Who a relay Space connects as.
pub(crate) enum Via<'a> {
    /// `relay:<id>`: the signed-in account.
    Account(&'a RelayAccount),
    /// `<relay>/m/<id>` with the Space's env token.
    Static {
        /// Relay base URL.
        relay: &'a str,
        /// The env token.
        token: &'a str,
    },
}

fn key_of(via: &Via<'_>) -> Key {
    match via {
        Via::Account(a) => Key::Account(a.url.clone()),
        Via::Static { relay, .. } => Key::Static((*relay).to_owned()),
    }
}

impl MeshClients {
    /// Records that Space `space` (its id) connected over `via`'s mesh.
    pub(crate) fn note_routed(&self, space: &str, via: &Via<'_>, provided: bool) {
        let key = key_of(via);
        let generation = self.generation(&key);
        self.routed
            .lock()
            .expect("routed")
            .insert(space.to_owned(), (key, provided, generation));
    }

    fn generation(&self, key: &Key) -> u64 {
        self.generations
            .lock()
            .expect("generations")
            .get(key)
            .copied()
            .unwrap_or(0)
    }

    /// Records that Space `space` (its id) took the relay's HTTPS path
    /// although it prefers the mesh (see [`MeshClients::fallbacks`]).
    pub(crate) fn note_fallback(&self, space: &str, via: &Via<'_>, machine_id: &str) {
        self.fallbacks.lock().expect("fallbacks").insert(
            space.to_owned(),
            (key_of(via), machine_id.to_owned(), Instant::now()),
        );
    }

    /// Why a Space on the relay's HTTPS path should reconnect now: its
    /// machine joined the mesh since (checked at most every `every`).
    /// Reported once; the reconnect picks the route again.
    pub(crate) async fn upgrade(&self, space: &str, every: Duration) -> Option<String> {
        let (key, machine) = {
            let mut fallbacks = self.fallbacks.lock().expect("fallbacks");
            let entry = fallbacks.get_mut(space)?;
            if entry.2.elapsed() < every {
                return None;
            }
            entry.2 = Instant::now();
            (entry.0.clone(), entry.1.clone())
        };
        let on_mesh = match self.nodes.lock().await.get(&key) {
            Some(Slot::Ready { dialer, .. }) => dialer.mesh().machine(&machine).is_some(),
            _ => false,
        };
        if !on_mesh {
            return None;
        }
        self.fallbacks.lock().expect("fallbacks").remove(space);
        Some("its machine joined the mesh".into())
    }

    /// Why a Space connected over the mesh must reconnect: its node can no
    /// longer use the mesh (the relay turned it off, or refused this
    /// device). Reconnecting applies `CUA_MESH` again, so `prefer` moves
    /// to the relay's HTTPS path and `require` says why it cannot.
    /// `policy(provided)` is the policy now for a Space one of your own
    /// hosts provides (`true`) or any other (`false`).
    pub(crate) async fn stale(
        &self,
        space: &str,
        policy: impl FnOnce(bool) -> MeshPolicy,
    ) -> Option<String> {
        let (key, provided, generation) =
            self.routed.lock().expect("routed").get(space).cloned()?;
        let reason = if !policy(provided).uses_mesh() {
            Some("the mesh was turned off".into())
        } else if self.generation(&key) != generation {
            // Another account signed in and the node started again: this
            // Space's forwards ended with the old node.
            Some("its mesh node was replaced".into())
        } else {
            None
        };
        let reason = match reason {
            Some(r) => Some(r),
            None => self.unusable(&key).await,
        }?;
        self.routed.lock().expect("routed").remove(space);
        Some(reason)
    }

    /// Why Space `space` (its id) lost the mesh, when it was connected over
    /// it and its node can no longer be used (a revoked device, the mesh
    /// turned off). Waits up to `wait` for the node to learn it: a call cut
    /// by the relay fails a moment before the relay's refusal arrives.
    /// Leaves the Space marked, so its next use reconnects.
    pub(crate) async fn cut_reason(&self, space: &str, wait: Duration) -> Option<String> {
        let (key, _, generation) = self.routed.lock().expect("routed").get(space).cloned()?;
        let deadline = Instant::now() + wait;
        loop {
            if self.generation(&key) != generation {
                return Some("its mesh node was replaced".into());
            }
            if let Some(reason) = self.unusable(&key).await {
                return Some(reason);
            }
            if Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Why `key`'s node can no longer be used, if it cannot.
    async fn unusable(&self, key: &Key) -> Option<String> {
        match self.nodes.lock().await.get(key) {
            Some(Slot::Ready { dialer, .. }) => dialer.mesh().unusable(),
            _ => Some("the mesh node is gone".into()),
        }
    }

    async fn dialer(&self, via: &Via<'_>) -> Result<Arc<Dialer>, String> {
        let account = match via {
            Via::Account(a) => a.account_subject().await,
            Via::Static { .. } => None,
        };
        self.dialer_with(key_of(via), account, || start(via)).await
    }

    /// The node for `key`, started by `start` when there is none, it can
    /// no longer be used, or another account is signed in than the one it
    /// connected for (its connection to the relay is that account's until
    /// it reconnects, so Spaces of the new account would not be on its
    /// map and would take the relay's HTTPS path).
    async fn dialer_with<F, Fut>(
        &self,
        key: Key,
        account: Option<String>,
        start: F,
    ) -> Result<Arc<Dialer>, String>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<(Dialer, Option<std::fs::File>), String>>,
    {
        let mut nodes = self.nodes.lock().await;
        match nodes.get(&key) {
            // A node the relay no longer coordinates (mesh turned off, or
            // this device refused): start over, which checks the relay.
            Some(Slot::Ready { dialer, .. }) if dialer.mesh().unusable().is_some() => {
                // Stop it now (forwards still holding it end): the next node
                // takes over this home's identity.
                dialer.mesh().shutdown();
                nodes.remove(&key);
            }
            Some(Slot::Ready {
                dialer,
                account: started,
                ..
            }) if account_changed(started, &account) => {
                tracing::info!("another account signed in: starting the mesh node again for it");
                dialer.mesh().shutdown();
                nodes.remove(&key);
            }
            Some(Slot::Ready { dialer, .. }) => return Ok(dialer.clone()),
            Some(Slot::Unsupported(at, why, started, every))
                if at.elapsed() < *every && !account_changed(started, &account) =>
            {
                return Err(why.clone());
            }
            _ => {}
        }
        match start().await {
            Ok((d, lock)) => {
                let d = Arc::new(d);
                *self
                    .generations
                    .lock()
                    .expect("generations")
                    .entry(key.clone())
                    .or_default() += 1;
                nodes.insert(
                    key,
                    Slot::Ready {
                        dialer: d.clone(),
                        _lock: lock,
                        account,
                    },
                );
                Ok(d)
            }
            Err(e) => {
                let every = recheck_after(&e);
                nodes.insert(
                    key,
                    Slot::Unsupported(Instant::now(), e.clone(), account, every),
                );
                Err(e)
            }
        }
    }

    /// A receiver per running node, bumped on each of its network maps.
    pub(crate) async fn peer_changes(&self) -> Vec<tokio::sync::watch::Receiver<u64>> {
        self.nodes
            .lock()
            .await
            .values()
            .filter_map(|slot| match slot {
                Slot::Ready { dialer, .. } => Some(dialer.mesh().subscribe_peers()),
                _ => None,
            })
            .collect()
    }

    /// Drops every node's loopback forwards and the connections they carry.
    /// Returns how many forwards were dropped and the Spaces that were
    /// connected through them (no longer marked routed: the caller drops
    /// their cached connections so their next call reconnects).
    pub(crate) async fn shed_forwards(&self) -> (usize, Vec<String>) {
        let spaces: Vec<String> = self
            .routed
            .lock()
            .expect("routed")
            .drain()
            .map(|(space, _)| space)
            .collect();
        let dialers: Vec<Arc<Dialer>> = self
            .nodes
            .lock()
            .await
            .values()
            .filter_map(|slot| match slot {
                Slot::Ready { dialer, .. } => Some(dialer.clone()),
                _ => None,
            })
            .collect();
        let mut n = 0;
        for d in dialers {
            n += d.forget_all().await;
        }
        (n, spaces)
    }

    /// The status of each node, for displays and measurements.
    pub(crate) async fn status(&self) -> Vec<(String, cua_mesh::Status)> {
        self.nodes
            .lock()
            .await
            .iter()
            .filter_map(|(key, slot)| match (key, slot) {
                (Key::Account(url) | Key::Static(url), Slot::Ready { dialer, .. }) => {
                    Some((url.clone(), dialer.mesh().status()))
                }
                _ => None,
            })
            .collect()
    }
}

#[cfg(test)]
impl MeshClients {
    /// A running node for `url`'s account, as if a Space had started it.
    pub(crate) async fn insert_for_test(&self, url: &str, dialer: Dialer) {
        self.nodes.lock().await.insert(
            Key::Account(url.to_owned()),
            Slot::Ready {
                dialer: Arc::new(dialer),
                _lock: None,
                account: None,
            },
        );
    }
}

async fn relay_has_mesh(url: &str) -> Result<(), String> {
    let info = cua_host::RelayClient::new(url)
        .map_err(|e| e.to_string())?
        .info()
        .await
        .map_err(|e| e.to_string())?;
    match info.mesh {
        Some(m) if m.version == cua_mesh::VERSION => Ok(()),
        Some(m) => Err(format!(
            "the relay speaks mesh v{}, this cua v{}",
            m.version,
            cua_mesh::VERSION
        )),
        None => Err("the relay has no mesh coordinator".into()),
    }
}

async fn start(via: &Via<'_>) -> Result<(Dialer, Option<std::fs::File>), String> {
    let (url, auth): (String, cua_mesh::AuthProvider) = match via {
        Via::Account(account) => {
            let account = (*account).clone();
            let url = account.url.clone();
            let auth: cua_mesh::AuthProvider = Arc::new(move || {
                let account = account.clone();
                Box::pin(async move {
                    let token = account
                        .tokens
                        .access_token()
                        .await
                        .map_err(|e| e.to_string())?;
                    let mut headers = vec![(
                        "x-cua-relay-authorization".to_owned(),
                        format!("Bearer {token}"),
                    )];
                    // Asked once per (re)connection to the coordinator: a
                    // fresh session, since a relay that restarted (the usual
                    // reason to reconnect) forgot the cached one.
                    if let Some(device) = &account.device {
                        device.reset_session().await;
                    }
                    if let Some(session) = account.device_session().await {
                        headers.push((cua_host::relay::DEVICE_SESSION_HEADER.to_owned(), session));
                    }
                    Ok(headers)
                })
            });
            (url, auth)
        }
        Via::Static { relay, .. } => ((*relay).to_owned(), cua_mesh::static_auth(Vec::new())),
    };
    relay_has_mesh(&url).await?;
    // One persistent node per Cua home and kind; a second process (a CLI
    // run next to the daemon) gets a short-lived one the relay forgets.
    let name = match via {
        Via::Account(_) => "client",
        Via::Static { .. } => "static-client",
    };
    let dir = cua_home::cua_home().join("mesh");
    let (identity, lock) = match lock_identity(&dir, name) {
        Some(lock) => (Some(dir.join(format!("{name}.json"))), Some(lock)),
        None => (None, None),
    };
    let dialer = start_dialer(&url, auth, identity).await?;
    Ok((dialer, lock))
}

/// Starts the client node. The relay binds a node key to the account that
/// first used it, for life. After signing in as another account on this
/// computer the saved key is the previous account's, and the relay refuses
/// it: the key is rotated (the identity file is replaced by a new one) and
/// the node starts again, so Spaces keep their mesh path instead of
/// silently falling back to the relay's HTTPS path. The relay still decides
/// whether the new key is accepted.
async fn start_dialer(
    url: &str,
    auth: cua_mesh::AuthProvider,
    identity: Option<std::path::PathBuf>,
) -> Result<Dialer, String> {
    let wait = Duration::from_secs(10);
    // Boxed: the SDK's futures nest deeply, and their layout check has a
    // fixed depth budget.
    match Box::pin(Dialer::start(url, auth.clone(), identity.clone(), wait)).await {
        Err(cua_mesh::Error::Refused(why))
            if why.contains(cua_mesh::coord::KEY_OWNED_BY_ANOTHER) && identity.is_some() =>
        {
            let path = identity.clone().expect("checked");
            tracing::info!(
                relay = %url,
                "this computer's mesh key belongs to the account that was signed in before; making a new one"
            );
            std::fs::remove_file(&path)
                .or_else(|e| match e.kind() {
                    std::io::ErrorKind::NotFound => Ok(()),
                    _ => Err(e),
                })
                .map_err(|e| format!("could not replace the mesh key: {e}"))?;
            Box::pin(Dialer::start(url, auth, identity, wait))
                .await
                .map_err(|e| e.to_string())
        }
        other => other.map_err(|e| e.to_string()),
    }
}

fn lock_identity(dir: &std::path::Path, name: &str) -> Option<std::fs::File> {
    std::fs::create_dir_all(dir).ok()?;
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(format!("{name}.lock")))
        .ok()?;
    f.try_lock().ok()?;
    Some(f)
}

/// Picks the route to `machine_id`. With [`MeshPolicy::Require`] an
/// unusable mesh is an error, never a silent fallback.
pub(crate) async fn connect_options(
    clients: &MeshClients,
    via: Via<'_>,
    machine_id: &str,
    policy: MeshPolicy,
) -> crate::Result<Route> {
    if policy == MeshPolicy::Off {
        return Ok(Route::Relay { fallback: None });
    }
    match try_mesh(clients, &via, machine_id).await {
        Ok((options, route)) => Ok(Route::Mesh(Box::new(options), route)),
        Err(reason) if policy == MeshPolicy::Require => Err(crate::Error::host(
            "the mesh",
            format!(
                "computer {machine_id} is not reachable over the mesh (CUA_MESH=require): {reason}"
            ),
        )),
        Err(reason) => {
            let relay = match &via {
                Via::Account(a) => a.url.as_str(),
                Via::Static { relay, .. } => relay,
            };
            announce_fallback(relay, machine_id, &reason);
            Ok(Route::Relay {
                fallback: Some(reason),
            })
        }
    }
}

async fn try_mesh(
    clients: &MeshClients,
    via: &Via<'_>,
    machine_id: &str,
) -> Result<(ConnectOptions, crate::ChannelRoute), String> {
    let dialer = clients.dialer(via).await?;
    let token = match via {
        Via::Static { token, .. } => Some(*token),
        Via::Account(_) => None,
    };
    let route = dialer
        .route(machine_id, token, Duration::from_secs(3))
        .await
        .map_err(|e| e.to_string())?;
    let mut options =
        ConnectOptions::parse(&format!("http://{}", route.local)).map_err(|e| e.to_string())?;
    if let Some(session) = &route.session {
        options = options.header(SESSION_HEADER, session.clone());
    }
    if let Some(token) = token {
        options = options.token(token);
    }
    // Look for a direct path before the first call (a LAN neighbour answers
    // within a round trip or two); without one the call is relayed.
    let path = dialer.mesh().warm(&route.peer, WARM).await;
    tracing::debug!(machine = %machine_id, ?path, "mesh path");
    // No direct path, and the relay carries no traffic: nothing to probe.
    let relay_stopped = || {
        let direct = matches!(
            dialer.mesh().path(&route.peer),
            Some(cua_mesh::Path::Direct(_))
        );
        dialer.mesh().relay_unavailable().filter(|_| !direct)
    };
    if let Some(why) = relay_stopped() {
        dialer.forget(machine_id).await;
        return Err(why);
    }
    // Check the path answers before committing to it.
    let probe = options.clone().probe_timeout(Duration::from_secs(8));
    match SpacesdClient::connect(probe).await {
        Ok(_) => Ok((
            options,
            crate::ChannelRoute::Mesh {
                dialer,
                peer: route.peer,
            },
        )),
        Err(e) => {
            let why = relay_stopped();
            dialer.forget(machine_id).await;
            Err(why.unwrap_or_else(|| format!("the mesh path did not answer: {e}")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(url: &str) -> RelayAccount {
        RelayAccount::new(url, Arc::new(cua_host::relay::StaticToken("t".into())))
    }

    #[tokio::test]
    async fn policy_off_never_touches_the_mesh() {
        let clients = MeshClients::default();
        let a = account("http://127.0.0.1:9");
        let route = connect_options(&clients, Via::Account(&a), "m1", MeshPolicy::Off)
            .await
            .unwrap();
        assert!(matches!(route, Route::Relay { fallback: None }));
    }

    #[tokio::test]
    async fn a_relay_without_a_mesh_falls_back_unless_required() {
        // The fake relay's /v1/info has no `mesh`: an older relay.
        let relay = cua_host::testing::FakeRelay::start().await;
        let clients = MeshClients::default();
        let a = account(&relay.url);
        let route = connect_options(&clients, Via::Account(&a), "m1", MeshPolicy::Prefer)
            .await
            .unwrap();
        // A fallback says why.
        let Route::Relay {
            fallback: Some(reason),
        } = route
        else {
            panic!("a fallback with its reason");
        };
        assert!(reason.contains("no mesh coordinator"), "{reason}");
        let err = connect_options(&clients, Via::Account(&a), "m1", MeshPolicy::Require)
            .await
            .err()
            .expect("require refuses the plaintext path");
        assert!(err.to_string().contains("CUA_MESH=require"), "{err}");
        let route = connect_options(
            &clients,
            Via::Static {
                relay: &relay.url,
                token: "env",
            },
            "m1",
            MeshPolicy::Prefer,
        )
        .await
        .unwrap();
        assert!(matches!(route, Route::Relay { fallback: Some(_) }));
    }

    #[test]
    fn a_fallback_is_announced_once_per_relay_and_computer() {
        // Unique names: the record is per process.
        let relay = "https://notice-test.relay.invalid";
        assert!(announce_fallback(
            relay,
            "nt-1",
            "the relay has no mesh coordinator"
        ));
        assert!(!announce_fallback(
            relay,
            "nt-1",
            "the relay has no mesh coordinator"
        ));
        assert!(announce_fallback(relay, "nt-2", "x"));
        assert!(announce_fallback(
            "https://notice-test-2.relay.invalid",
            "nt-1",
            "x"
        ));
        let m = FallbackNotice {
            relay: relay.into(),
            machine: "nt-1".into(),
            reason: "the relay has no mesh coordinator".into(),
        }
        .message();
        assert!(m.contains("relay's HTTPS path"), "{m}");
        assert!(m.contains("can read this session"), "{m}");
        assert!(m.contains("CUA_MESH=require"), "{m}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shedding_drops_forwards_and_marks_their_spaces_to_reconnect() {
        let coord = cua_mesh::testing::FakeCoordinator::start(cua_mesh::Mode::Account).await;
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = cua_mesh::MeshConfig::new(
            coord.url.clone(),
            cua_mesh::NodeKind::Machine,
            Some(dir.path().join("m.json")),
            cua_mesh::static_auth(vec![("x-cua-machine-id".into(), "m1".into())]),
        );
        cfg.stun = vec![coord.stun.to_string()];
        let machine = cua_mesh::Mesh::start(cfg).await.unwrap();
        machine.wait_ready(Duration::from_secs(10)).await.unwrap();
        let dialer = Arc::new(
            Dialer::start(
                &coord.url,
                cua_mesh::static_auth(Vec::new()),
                None,
                Duration::from_secs(10),
            )
            .await
            .unwrap(),
        );
        let route = dialer
            .route("m1", None, Duration::from_secs(10))
            .await
            .unwrap();
        let clients = MeshClients::default();
        let key = Key::Account(coord.url.clone());
        clients.nodes.lock().await.insert(
            key.clone(),
            Slot::Ready {
                dialer: dialer.clone(),
                _lock: None,
                account: None,
            },
        );
        clients
            .routed
            .lock()
            .unwrap()
            .insert("relay:m1".into(), (key, false, 0));

        let (n, spaces) = clients.shed_forwards().await;
        assert_eq!((n, spaces), (1, vec!["relay:m1".to_owned()]));
        // The forward's port is closed by the time shedding returns (not a
        // moment later); the Space is no longer routed.
        assert!(tokio::net::TcpStream::connect(route.local).await.is_err());
        assert!(clients.routed.lock().unwrap().is_empty());
        // The next route opens a fresh forward.
        let again = dialer
            .route("m1", None, Duration::from_secs(10))
            .await
            .unwrap();
        assert!(tokio::net::TcpStream::connect(again.local).await.is_ok());
        machine.shutdown();
    }

    /// Without a direct path, a relay at its monthly limit is the reason a
    /// connection gives, well before the probe would time out.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_relay_at_its_monthly_limit_is_named_at_once() {
        let coord = cua_mesh::testing::FakeCoordinator::start(cua_mesh::Mode::Account).await;
        coord.set_relay_limited(true);
        coord.disable_discovery();
        let cfg = cua_mesh::MeshConfig::new(
            coord.url.clone(),
            cua_mesh::NodeKind::Machine,
            None,
            cua_mesh::static_auth(vec![("x-cua-machine-id".into(), "m1".into())]),
        );
        let machine = cua_mesh::Mesh::start(cfg).await.unwrap();
        machine.wait_ready(Duration::from_secs(10)).await.unwrap();
        let cfg = cua_mesh::MeshConfig::new(
            coord.url.clone(),
            cua_mesh::NodeKind::Client,
            None,
            cua_mesh::static_auth(Vec::new()),
        );
        let dialer = Dialer::start_with_config(cfg, Duration::from_secs(10))
            .await
            .unwrap();
        let clients = MeshClients::default();
        clients.insert_for_test(&coord.url, dialer).await;
        let a = account(&coord.url);
        for _ in 0..2 {
            let err = connect_options(&clients, Via::Account(&a), "m1", MeshPolicy::Require)
                .await
                .err()
                .expect("no path");
            assert!(
                err.to_string().contains("relay monthly limit reached"),
                "{err}"
            );
        }
        // The second one knew before it dialed.
        let started = Instant::now();
        let route = connect_options(&clients, Via::Account(&a), "m1", MeshPolicy::Prefer)
            .await
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(4));
        let Route::Relay {
            fallback: Some(reason),
        } = route
        else {
            panic!("a fallback with its reason");
        };
        assert!(reason.contains("relay monthly limit reached"), "{reason}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_space_on_a_mesh_the_relay_turned_off_reconnects() {
        let coord = cua_mesh::testing::FakeCoordinator::start(cua_mesh::Mode::Account).await;
        // After the relay closes the session the node waits a random
        // backoff plus up to 10 s of spread before it asks again; the
        // test only cares what the node learns then, not how long it waits.
        let mut cfg = cua_mesh::MeshConfig::new(
            coord.url.clone(),
            cua_mesh::NodeKind::Client,
            None,
            cua_mesh::static_auth(Vec::new()),
        );
        cfg.reconnect_speedup = 1000;
        let dialer = Dialer::start_with_config(cfg, Duration::from_secs(10))
            .await
            .unwrap();
        let clients = MeshClients::default();
        let key = Key::Account(coord.url.clone());
        clients.nodes.lock().await.insert(
            key.clone(),
            Slot::Ready {
                dialer: Arc::new(dialer),
                _lock: None,
                account: None,
            },
        );
        clients
            .routed
            .lock()
            .unwrap()
            .insert("relay:m1".into(), (key, false, 0));
        assert!(
            clients
                .stale("relay:m1", |_| MeshPolicy::Prefer)
                .await
                .is_none(),
            "mesh still on"
        );

        // The relay turns its mesh off.
        coord.set_mesh(false);
        // A call cut at that moment is explained (the node is unusable).
        let cut = clients
            .cut_reason("relay:m1", Duration::from_secs(5))
            .await
            .expect("the cut is explained");
        assert!(cut.contains("no mesh coordinator"), "{cut}");
        // Spaces that never used the mesh are never explained this way.
        assert!(
            clients
                .cut_reason("relay:other", Duration::from_secs(5))
                .await
                .is_none()
        );
        let mut reason = None;
        for _ in 0..200 {
            reason = clients.stale("relay:m1", |_| MeshPolicy::Prefer).await;
            if reason.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let reason = reason.expect("the connection is reported stale");
        assert!(reason.contains("no mesh coordinator"), "{reason}");
        // Reported once: the reconnect picks the route again.
        assert!(
            clients
                .stale("relay:m1", |_| MeshPolicy::Prefer)
                .await
                .is_none()
        );
    }

    fn as_account(token: &'static str) -> cua_mesh::AuthProvider {
        cua_mesh::static_auth(vec![(
            "x-cua-relay-authorization".into(),
            format!("Bearer {token}"),
        )])
    }

    /// The daemon's node is connected as the account that was signed in
    /// when it started. When another account signs in, the node is started
    /// again for it (with a new key), instead of staying on the previous
    /// account's map where the new account's computers are missing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_running_node_is_replaced_when_another_account_signs_in() {
        let coord = cua_mesh::testing::FakeCoordinator::start(cua_mesh::Mode::Account).await;
        let dir = tempfile::tempdir().unwrap();
        let identity = dir.path().join("client.json");
        let clients = MeshClients::default();
        let key = Key::Account(coord.url.clone());
        let starter = |token: &'static str| {
            let (url, identity) = (coord.url.clone(), identity.clone());
            move || async move {
                let d = start_dialer(&url, as_account(token), Some(identity)).await?;
                Ok::<_, String>((d, None))
            }
        };
        let a = clients
            .dialer_with(key.clone(), Some("sub-a".into()), starter("a"))
            .await
            .unwrap();
        let key_a = a.mesh().node_key();
        // The same account again: the same node.
        let again = clients
            .dialer_with(key.clone(), Some("sub-a".into()), starter("a"))
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&a, &again));
        // A session that does not say who it is never restarts the node.
        let unknown = clients
            .dialer_with(key.clone(), None, starter("a"))
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&a, &unknown));

        // Another account signs in.
        let b = clients
            .dialer_with(key.clone(), Some("sub-b".into()), starter("b"))
            .await
            .unwrap();
        assert!(!Arc::ptr_eq(&a, &b), "a new node for the new account");
        assert_ne!(b.mesh().node_key(), key_a, "with a new key");
        assert!(b.mesh().unusable().is_none());

        // A Space connected through A's node lost its forwards with it:
        // it reconnects (once), through B's node.
        clients.routed.lock().unwrap().insert(
            "relay:m1".into(),
            (key.clone(), false, 1), // the first node's generation
        );
        let why = clients.stale("relay:m1", |_| MeshPolicy::Prefer).await;
        assert_eq!(why.as_deref(), Some("its mesh node was replaced"));
        assert!(
            clients
                .stale("relay:m1", |_| MeshPolicy::Prefer)
                .await
                .is_none()
        );
        // A Space routed through B's node is fine, until A signs in again.
        clients.routed.lock().unwrap().insert(
            "relay:m2".into(),
            (key.clone(), false, clients.generation(&key)),
        );
        assert!(
            clients
                .stale("relay:m2", |_| MeshPolicy::Prefer)
                .await
                .is_none()
        );
        let a_again = clients
            .dialer_with(key.clone(), Some("sub-a".into()), starter("a"))
            .await
            .unwrap();
        assert!(!Arc::ptr_eq(&a_again, &b));
        assert_eq!(
            clients
                .stale("relay:m2", |_| MeshPolicy::Prefer)
                .await
                .as_deref(),
            Some("its mesh node was replaced")
        );
        a_again.mesh().shutdown();
    }

    /// Signing in as another account on this computer: the saved node key
    /// belongs to the previous account, so it is rotated and the node joins
    /// the mesh as the new account.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_node_key_of_the_previous_account_is_rotated() {
        let coord = cua_mesh::testing::FakeCoordinator::start(cua_mesh::Mode::Account).await;
        let dir = tempfile::tempdir().unwrap();
        let identity = dir.path().join("client.json");
        // Signed in as A: the node registers its key.
        let a = start_dialer(&coord.url, as_account("a"), Some(identity.clone()))
            .await
            .unwrap();
        let key_a = a.mesh().node_key();
        a.mesh().shutdown();

        // The same key as B is refused by the coordinator.
        let refused = Dialer::start(
            &coord.url,
            as_account("b"),
            Some(identity.clone()),
            Duration::from_secs(10),
        )
        .await;
        assert!(
            matches!(&refused, Err(cua_mesh::Error::Refused(m)) if m.contains("another owner")),
            "{:?}",
            refused.err()
        );

        // Starting the way Spaces does rotates the key and joins.
        let b = start_dialer(&coord.url, as_account("b"), Some(identity.clone()))
            .await
            .unwrap();
        assert_ne!(b.mesh().node_key(), key_a, "a new node key");
        assert!(b.mesh().unusable().is_none());
        b.mesh().shutdown();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_space_that_fell_back_moves_to_the_mesh_once_its_machine_joins() {
        let coord = cua_mesh::testing::FakeCoordinator::start(cua_mesh::Mode::Account).await;
        let dialer = Dialer::start(
            &coord.url,
            cua_mesh::static_auth(Vec::new()),
            None,
            Duration::from_secs(10),
        )
        .await
        .unwrap();
        let clients = MeshClients::default();
        let a = account(&coord.url);
        clients.nodes.lock().await.insert(
            Key::Account(coord.url.clone()),
            Slot::Ready {
                dialer: Arc::new(dialer),
                _lock: None,
                account: None,
            },
        );
        clients.note_fallback("relay:late", &Via::Account(&a), "late");
        // Not on the mesh yet, and checked at most every `every`.
        assert!(
            clients
                .upgrade("relay:late", Duration::ZERO)
                .await
                .is_none()
        );
        // The machine's driver joins.
        let machine = cua_mesh::Mesh::start(cua_mesh::MeshConfig::new(
            coord.url.clone(),
            cua_mesh::NodeKind::Machine,
            None,
            cua_mesh::static_auth(vec![("x-cua-machine-id".into(), "late".into())]),
        ))
        .await
        .unwrap();
        machine.wait_ready(Duration::from_secs(10)).await.unwrap();
        let mut reason = None;
        for _ in 0..200 {
            reason = clients.upgrade("relay:late", Duration::ZERO).await;
            if reason.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(reason.as_deref(), Some("its machine joined the mesh"));
        // Reported once.
        assert!(
            clients
                .upgrade("relay:late", Duration::ZERO)
                .await
                .is_none()
        );
        // A Space that never fell back is never upgraded.
        assert!(
            clients
                .upgrade("relay:other", Duration::ZERO)
                .await
                .is_none()
        );
        machine.shutdown();
    }

    #[test]
    fn provided_guests_get_cua_mesh() {
        let env = provided_space_env();
        let v = env.get(cua_mesh::policy::ENV).expect("CUA_MESH");
        assert!(MeshPolicy::parse(v).is_some(), "{v}");
        assert_eq!(env.len(), 1, "{env:?}");
    }

    #[tokio::test]
    async fn a_space_on_the_mesh_reconnects_when_the_mesh_is_turned_off() {
        let clients = MeshClients::default();
        clients.routed.lock().unwrap().insert(
            "relay:m1".into(),
            (Key::Account("http://relay".into()), false, 0),
        );
        // Off now (CUA_MESH=off, or the app left the channel that uses it):
        // the cached connection is dropped and reconnects over HTTPS.
        let reason = clients.stale("relay:m1", |_| MeshPolicy::Off).await;
        assert_eq!(reason.as_deref(), Some("the mesh was turned off"));
        assert!(
            clients
                .stale("relay:m1", |_| MeshPolicy::Off)
                .await
                .is_none()
        );
        // A Space that never used the mesh is never stale.
        assert!(
            clients
                .stale("relay:m2", |_| MeshPolicy::Off)
                .await
                .is_none()
        );
    }

    #[test]
    fn a_refused_node_is_tried_again_sooner_than_a_relay_without_a_mesh() {
        assert!(recheck_after("mesh refused: HTTP 403: not enrolled") < RECHECK);
        assert!(recheck_after("mesh unreachable: the mesh coordinator did not answer") < RECHECK);
        assert!(
            recheck_after(
                "mesh unreachable: the mesh coordinator did not answer (connected, waiting for the initial network map)"
            ) < RECHECK
        );
        assert!(recheck_after("HTTP 503: service unavailable") < RECHECK);
        assert_eq!(recheck_after("the relay has no mesh coordinator"), RECHECK);
        assert_eq!(
            recheck_after("the relay speaks mesh v2, this cua v1"),
            RECHECK
        );
        assert_eq!(
            recheck_after("mesh unsupported: the relay has no mesh coordinator"),
            RECHECK
        );
    }

    #[test]
    fn the_policy_reads_cua_mesh() {
        assert_eq!(MeshPolicy::parse("off"), Some(MeshPolicy::Off));
        assert_eq!(MeshPolicy::parse(" REQUIRE "), Some(MeshPolicy::Require));
        assert_eq!(MeshPolicy::parse(""), None);
        assert_eq!(MeshPolicy::parse("prefer"), Some(MeshPolicy::Prefer));
    }
}
