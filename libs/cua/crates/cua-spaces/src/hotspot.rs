//! Hotspot: a Space borrows this machine's network.
//!
//! `TunnelService.StartHotspot` starts a SOCKS5 listener on the guest's
//! loopback and returns a ticketed WebSocket. This module keeps that socket
//! open and serves it with `cua_hotspot::peer::serve_streams`, dialing each
//! of the guest's outbound connections from here. The hotspot lives as long
//! as the [`Hotspot`] (in the daemon, until `hotspot_stop` or release), not
//! as long as some app window: it no longer needs the Cua Spaces app.

use crate::error::{Error, Result};
use crate::space::Space;
use cua_spacesd_client::pb;
use futures_util::{SinkExt, StreamExt};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio_tungstenite::tungstenite;

/// A connection the dialer made: TCP from this host, or a stream through
/// an exit (a SOCKS5 proxy, another Space's exit).
pub trait ExitIo: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send> ExitIo for T {}

/// A boxed [`ExitIo`].
pub type ExitStream = Box<dyn ExitIo>;

/// `s`, boxed as an [`ExitStream`].
pub fn boxed(s: tokio::net::TcpStream) -> ExitStream {
    Box::new(s)
}

/// How this machine dials the guest's outbound connections.
pub type Dialer = Arc<
    dyn Fn(String, u16) -> Pin<Box<dyn Future<Output = std::io::Result<ExitStream>> + Send>>
        + Send
        + Sync,
>;

/// The default dialer. Under Secure Spaces it is TCP from this host with
/// the default Space rules applied first ([`crate::exit::ExitPolicy`]): the
/// internet only, never this computer's own services, its local network or
/// cloud metadata. Without the experiment it is plain TCP from this host,
/// as it always was.
pub fn direct_dialer() -> Dialer {
    if cua_vmm::network::Mode::from_env() == cua_vmm::network::Mode::Secure {
        return crate::exit::this_machine(Arc::new(crate::exit::ExitPolicy::default_internet()));
    }
    Arc::new(|host, port| {
        Box::pin(async move {
            tokio::net::TcpStream::connect((host.as_str(), port))
                .await
                .map(boxed)
        })
    })
}

/// Options for [`Space::start_hotspot`].
#[derive(Clone)]
pub struct HotspotOptions {
    /// Guest loopback SOCKS port (0 = 1080).
    pub socks_port: u32,
    /// Point the guest's system proxy at the hotspot. Default false under
    /// Secure Spaces (true without the experiment, as before).
    pub set_system_proxy: bool,
    /// Destinations that keep the guest's own network.
    pub bypass: Vec<String>,
    /// How outbound connections are dialed here. `None` is TCP from this
    /// computer: under Secure Spaces, [`crate::Spaces::hotspot_start`]
    /// applies the network rules saved for the Space, as they are when each
    /// connection is made; [`Space::start_hotspot`], which has no saved
    /// rules to go by, uses [`direct_dialer`].
    pub dialer: Option<Dialer>,
}

impl Default for HotspotOptions {
    fn default() -> Self {
        Self {
            socks_port: 0,
            // Under Secure Spaces the guest's proxy settings stay as they
            // are unless the caller asks: pointing every app in the Space
            // at this computer's network is a choice, not a side effect.
            set_system_proxy: cua_vmm::network::Mode::from_env() == cua_vmm::network::Mode::Legacy,
            bypass: vec![],
            dialer: None,
        }
    }
}

impl std::fmt::Debug for HotspotOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HotspotOptions")
            .field("socks_port", &self.socks_port)
            .field("set_system_proxy", &self.set_system_proxy)
            .field("bypass", &self.bypass)
            .finish()
    }
}

/// The next [`Hotspot::owner`].
static NEXT_HOTSPOT_OWNER: AtomicU64 = AtomicU64::new(1);

fn next_owner() -> u64 {
    NEXT_HOTSPOT_OWNER.fetch_add(1, Ordering::Relaxed)
}

/// A running hotspot. Stops when dropped.
pub struct Hotspot {
    space: Space,
    /// See [`Hotspot::owner`].
    owner: u64,
    hotspot_id: String,
    socks_address: String,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl std::fmt::Debug for Hotspot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hotspot")
            .field("space", &self.space.id().to_string())
            .field("hotspot_id", &self.hotspot_id)
            .field("socks_address", &self.socks_address)
            .finish()
    }
}

/// Hotspot state as reported by the Space.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct HotspotStatus {
    /// Space id.
    pub space: String,
    /// `stopped`, `waiting_for_peer` or `active`.
    pub state: String,
    /// Hotspot id.
    pub hotspot_id: String,
    /// Guest SOCKS address.
    pub socks_address: String,
    /// Open relayed connections.
    pub active_connections: u32,
    /// Bytes out of the guest.
    pub bytes_out: u64,
    /// Bytes into the guest.
    pub bytes_in: u64,
    /// Whether this process serves it.
    pub served_here: bool,
}

/// The refusal for a `hotspot_start` nobody confirmed: it opens this
/// computer's network (and its local network) to the Space.
pub fn require_confirmed(confirm: Option<bool>) -> Result<()> {
    // Part of Secure Spaces: without the experiment `hotspot_start` is as it
    // always was.
    if confirm == Some(true) || cua_vmm::network::Mode::from_env() == cua_vmm::network::Mode::Legacy
    {
        Ok(())
    } else {
        Err(Error::invalid(
            "hotspot_start sends the Space's internet traffic out through this computer's network \
             (its own rules still apply: the internet only unless they allow more). Ask the \
             user, and call again with confirm=true only if they say yes.",
        ))
    }
}

impl Space {
    /// Starts the hotspot and serves its egress from this machine.
    pub async fn start_hotspot(&self, options: HotspotOptions) -> Result<Hotspot> {
        self.require("hotspot")?;
        let resp = self
            .spacesd()?
            .tunnel()
            .start_hotspot(pb::StartHotspotRequest {
                socks_port: options.socks_port,
                set_system_proxy: options.set_system_proxy,
                bypass: options.bypass.clone(),
                ticket_ttl: None,
            })
            .await
            .map_err(cua_spacesd_client::Error::from)?
            .into_inner();
        let ws_path = if resp.ws_path.is_empty() {
            format!(
                "{}?ticket={}",
                cua_proto::metadata::HOTSPOT_WS_PATH,
                resp.ticket
            )
        } else {
            resp.ws_path.clone()
        };
        let ws = match self.open_websocket("hotspot", &ws_path, None).await {
            Ok(ws) => ws,
            Err(e) => {
                let _ = self
                    .spacesd()?
                    .tunnel()
                    .stop_hotspot(pb::StopHotspotRequest {
                        hotspot_id: resp.hotspot_id.clone(),
                    })
                    .await;
                return Err(e);
            }
        };
        let (sink, stream) = ws.split();
        let sink = sink.with(|bytes: Vec<u8>| async move {
            Ok::<_, tungstenite::Error>(tungstenite::Message::Binary(bytes.into()))
        });
        let source = stream.filter_map(|m| async move {
            match m {
                Ok(tungstenite::Message::Binary(b)) => Some(b.to_vec()),
                _ => None,
            }
        });
        let dialer = options.dialer.unwrap_or_else(direct_dialer);
        let space_id = self.id().to_string();
        let task = tokio::spawn(async move {
            cua_hotspot::peer::serve_streams(
                Box::pin(source),
                Box::pin(sink),
                move |host, port| dialer(host, port),
            )
            .await;
            tracing::info!(space = %space_id, "hotspot socket closed");
        });
        Ok(Hotspot {
            space: self.clone(),
            owner: next_owner(),
            hotspot_id: resp.hotspot_id,
            socks_address: resp.socks_address,
            task: Some(task),
        })
    }

    /// `TunnelService.GetHotspotStatus`.
    pub async fn hotspot_status(&self) -> Result<HotspotStatus> {
        self.require("hotspot")?;
        let s = self
            .spacesd()?
            .tunnel()
            .get_hotspot_status(pb::GetHotspotStatusRequest {})
            .await
            .map_err(cua_spacesd_client::Error::from)?
            .into_inner();
        Ok(HotspotStatus {
            space: self.id().to_string(),
            state: match pb::HotspotState::try_from(s.state).unwrap_or_default() {
                pb::HotspotState::Active => "active",
                pb::HotspotState::WaitingForPeer => "waiting_for_peer",
                pb::HotspotState::Stopped => "stopped",
                pb::HotspotState::Unspecified => "unknown",
            }
            .into(),
            hotspot_id: s.hotspot_id,
            socks_address: s.socks_address,
            active_connections: s.active_connections,
            bytes_out: s.bytes_out,
            bytes_in: s.bytes_in,
            served_here: false,
        })
    }
}

impl Hotspot {
    /// A hotspot that is served until dropped, without a guest's half.
    #[cfg(test)]
    pub(crate) fn fake(space: Space, id: &str) -> Hotspot {
        Hotspot {
            space,
            owner: next_owner(),
            hotspot_id: id.into(),
            socks_address: "127.0.0.1:1080".into(),
            task: Some(tokio::spawn(std::future::pending())),
        }
    }

    /// Which start on this computer this hotspot came from. Unlike
    /// [`Self::id`], which the guest chooses, no guest can repeat it. A
    /// re-attached hotspot keeps the one it had.
    pub(crate) fn owner(&self) -> u64 {
        self.owner
    }

    /// Hotspot id, as the guest reported it.
    pub fn id(&self) -> &str {
        &self.hotspot_id
    }

    /// Guest-side SOCKS5 address (for example `127.0.0.1:1080`).
    pub fn socks_address(&self) -> &str {
        &self.socks_address
    }

    /// The Space.
    pub fn space(&self) -> &Space {
        &self.space
    }

    /// Whether the egress socket is still being served.
    pub fn is_running(&self) -> bool {
        self.task.as_ref().is_some_and(|t| !t.is_finished())
    }

    /// Current status from the Space, marked as served here.
    pub async fn status(&self) -> Result<HotspotStatus> {
        let mut s = self.space.hotspot_status().await?;
        s.served_here = self.is_running();
        Ok(s)
    }

    /// Stops the hotspot in the Space and closes the socket.
    pub async fn stop(mut self) -> Result<()> {
        let r = self
            .space
            .spacesd()?
            .tunnel()
            .stop_hotspot(pb::StopHotspotRequest {
                hotspot_id: self.hotspot_id.clone(),
            })
            .await;
        if let Some(t) = self.task.take() {
            t.abort();
        }
        r.map_err(cua_spacesd_client::Error::from)?;
        Ok(())
    }
}

impl Drop for Hotspot {
    fn drop(&mut self) {
        if let Some(t) = self.task.take() {
            t.abort();
        }
    }
}

impl crate::Spaces {
    /// Starts (or restarts) the hotspot for a Space and keeps it running in
    /// this process until [`crate::Spaces::hotspot_stop`] or release. It
    /// takes the place of the exit this process keeps for the Space.
    ///
    /// Without a dialer of its own, every connection passes the Space's
    /// saved network rules as they are then. When they can't be read or
    /// applied, or are missing for a Space that had them, the connection is
    /// refused; at the start, it is not started and an exit stays.
    pub async fn hotspot_start(
        &self,
        space: &str,
        mut options: HotspotOptions,
    ) -> Result<HotspotStatus> {
        let key = self.space(space).await?.id().to_string();
        // A reconcile must not start or change the exit half way through.
        let _turn = self.inner.exits.turn(&key).await;
        if options.dialer.is_none()
            && cua_vmm::network::Mode::from_env() == cua_vmm::network::Mode::Secure
        {
            let seen = Arc::default();
            crate::exit::ExitPolicy::of(&self.saved_network(&key, &seen).await?)?;
            options.dialer = Some(crate::exit::this_machine_saved(
                self.clone(),
                key.clone(),
                seen,
            ));
        }
        self.retire_exit(&key).await;
        Ok(self.hotspot_start_owned(&key, options).await?.0)
    }

    /// [`Self::hotspot_start`] for the exit itself, in the Space's turn:
    /// also returns the hotspot's [`Hotspot::owner`].
    pub(crate) async fn hotspot_start_owned(
        &self,
        space: &str,
        options: HotspotOptions,
    ) -> Result<(HotspotStatus, u64)> {
        let s = self.space(space).await?;
        let key = s.id().to_string();
        if let Some(old) = self.inner.hotspots.lock().await.remove(&key) {
            let _ = old.stop().await;
        }
        let hotspot = s.start_hotspot(options.clone()).await?;
        let status = HotspotStatus {
            space: key.clone(),
            state: "waiting_for_peer".into(),
            hotspot_id: hotspot.id().into(),
            socks_address: hotspot.socks_address().into(),
            active_connections: 0,
            bytes_out: 0,
            bytes_in: 0,
            served_here: true,
        };
        let owner = hotspot.owner();
        self.inner
            .hotspots
            .lock()
            .await
            .insert(key.clone(), hotspot);
        self.supervise_hotspot(key, owner, options);
        Ok((status, owner))
    }

    /// Re-starts the hotspot of `key` when its guest daemon restarts (the
    /// socket closes and the new daemon has no hotspot), until it is
    /// stopped or replaced (another `owner`, with its own supervisor).
    fn supervise_hotspot(&self, key: String, owner: u64, options: HotspotOptions) {
        use crate::reattach::{Health, Policy, supervise};
        let spaces = self.clone();
        tokio::spawn(async move {
            let health = {
                let (spaces, key) = (spaces.clone(), key.clone());
                move || {
                    let (spaces, key) = (spaces.clone(), key.clone());
                    async move {
                        let (id, running) = {
                            let map = spaces.inner.hotspots.lock().await;
                            match map.get(&key) {
                                Some(h) if h.owner() == owner => {
                                    (h.id().to_string(), h.is_running())
                                }
                                _ => return Health::Gone,
                            }
                        };
                        if !running {
                            return Health::Down;
                        }
                        // The socket is open; does the guest still have its
                        // half? A restarted daemon reports no hotspot.
                        let Ok(space) = spaces.space(&key).await else {
                            return Health::Healthy;
                        };
                        match space.hotspot_status().await {
                            Ok(s) if s.state == "stopped" || s.hotspot_id != id => Health::Down,
                            _ => Health::Healthy,
                        }
                    }
                }
            };
            let reattach = {
                let (spaces, key) = (spaces.clone(), key.clone());
                move || {
                    let (spaces, key, options) = (spaces.clone(), key.clone(), options.clone());
                    async move { spaces.reattach_hotspot(&key, owner, options).await }
                }
            };
            supervise(Policy::default(), health, reattach).await;
        });
    }

    /// Starts the hotspot of `key` again for the supervisor of `owner`, which
    /// the new one keeps. One that was stopped or replaced meanwhile is left
    /// alone: these `options` (and the rules their dialer applies) are no
    /// longer the Space's.
    async fn reattach_hotspot(
        &self,
        key: &str,
        owner: u64,
        options: HotspotOptions,
    ) -> std::result::Result<crate::reattach::Attempt, String> {
        use crate::reattach::Attempt;
        let space = self.space(key).await.map_err(|e| e.to_string())?;
        // Hold the map across the start so a stop cannot slip in.
        let mut map = self.inner.hotspots.lock().await;
        if !map.get(key).is_some_and(|h| h.owner() == owner) {
            return Ok(Attempt::Unsupported);
        }
        let mut fresh = match space.start_hotspot(options).await {
            Ok(fresh) => fresh,
            Err(e) => {
                if matches!(
                    e,
                    crate::Error::Env(cua_spacesd_client::Error::Transport(_))
                ) {
                    drop(map);
                    self.forget_stale_connection(key).await;
                }
                return Err(e.to_string());
            }
        };
        tracing::info!(space = %key, "hotspot re-attached after the guest daemon restarted");
        fresh.owner = owner;
        map.insert(key.to_string(), fresh);
        Ok(Attempt::Attached)
    }

    /// Stops the hotspot of one Space, or of every Space when `None`.
    /// Returns the Spaces that were stopped. A guest that does not answer
    /// keeps none of the others going: every one is stopped, and the first
    /// failure is returned after that.
    pub async fn hotspot_stop(&self, space: Option<&str>) -> Result<Vec<String>> {
        let mut map = self.inner.hotspots.lock().await;
        let keys: Vec<String> = match space {
            Some(s) => vec![self.resolve(s)?.to_string()],
            None => map.keys().cloned().collect(),
        };
        let stops = keys.into_iter().filter_map(|k| {
            let h = map.remove(&k)?;
            Some(async move { h.stop().await.map(|()| k) })
        });
        futures_util::future::join_all(stops)
            .await
            .into_iter()
            .collect()
    }

    /// Status of the hotspots this process serves (or of one Space).
    pub async fn hotspot_statuses(&self, space: Option<&str>) -> Result<Vec<HotspotStatus>> {
        let map = self.inner.hotspots.lock().await;
        let mut out = vec![];
        match space {
            Some(s) => {
                let key = self.resolve(s)?.to_string();
                match map.get(&key) {
                    Some(h) => out.push(h.status().await?),
                    None => {
                        drop(map);
                        out.push(self.space(s).await?.hotspot_status().await?);
                    }
                }
            }
            None => {
                for h in map.values() {
                    out.push(h.status().await?);
                }
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reattach::Attempt;

    #[tokio::test]
    async fn a_superseded_supervisor_leaves_the_newer_hotspot_alone() {
        let guest = cua_spacesd_client::testing::MockServer::start(Default::default()).await;
        guest.state.advertise(&["hotspot"]);
        let home = tempfile::tempdir().unwrap();
        let spaces = crate::Spaces::builder().home(home.path()).build();
        let key = spaces
            .add(&guest.url(), None, Some("s".into()))
            .await
            .unwrap()
            .id;
        let space = spaces.space(&key).await.unwrap();
        // The guest names its hotspots, and gave both the same id.
        let stale = Hotspot::fake(space.clone(), "same").owner();
        let newer = Hotspot::fake(space, "same");
        let own = newer.owner();
        assert_ne!(stale, own);
        spaces
            .inner
            .hotspots
            .lock()
            .await
            .insert(key.clone(), newer);

        let r = spaces
            .reattach_hotspot(&key, stale, HotspotOptions::default())
            .await;
        assert_eq!(r, Ok(Attempt::Unsupported));
        {
            let map = spaces.inner.hotspots.lock().await;
            assert_eq!(map[&key].owner(), own);
            assert!(map[&key].is_running());
        }

        // Its own supervisor does ask the guest, which here has no hotspot.
        let r = spaces
            .reattach_hotspot(&key, own, HotspotOptions::default())
            .await;
        assert!(r.unwrap_err().contains("mock: hotspot"));

        // Stopped meanwhile: nothing to bring back.
        spaces.inner.hotspots.lock().await.remove(&key);
        let r = spaces
            .reattach_hotspot(&key, own, HotspotOptions::default())
            .await;
        assert_eq!(r, Ok(Attempt::Unsupported));
    }

    #[tokio::test]
    async fn stopping_every_hotspot_goes_on_past_a_guest_that_does_not_answer() {
        let home = tempfile::tempdir().unwrap();
        let spaces = crate::Spaces::builder().home(home.path()).build();
        let mut guests = vec![];
        for name in ["a", "b", "c"] {
            // None of them knows StopHotspot.
            let guest = cua_spacesd_client::testing::MockServer::start(Default::default()).await;
            let key = spaces
                .add(&guest.url(), None, Some(name.into()))
                .await
                .unwrap()
                .id;
            let hotspot = Hotspot::fake(spaces.space(&key).await.unwrap(), name);
            spaces.inner.hotspots.lock().await.insert(key, hotspot);
            guests.push(guest);
        }
        // The failure is still told, and nothing is left sharing the network.
        assert!(spaces.hotspot_stop(None).await.is_err());
        let left = spaces.inner.hotspots.lock().await.len();
        assert_eq!(left, 0, "{left} hotspots still share this network");
    }
}
