//! `cua share` in the daemon: the share records, the gateway that serves
//! them on a Unix socket, the port forwards into Spaces, and the sweep that
//! ends shares at their TTL. The host's relay-joined cua-spacesd forwards
//! `/share/...` to the gateway; this module never listens on a network
//! address.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cua_share::{
    Access, Gateway, GatewayConfig, GatewayHandle, Owner, REFUSED_TCP_PORTS, Share, ShareStore,
    TCP_TTL, Target, TcpEndpoint, UpstreamResolver, check_ttl, random_hex,
};

/// Public TCP shares one tree of Spaces (a Space and every child it made)
/// may hold at once. The relay also caps each account and machine.
pub const TCP_SHARES_PER_TREE: usize = 2;

/// Shares the agents of one tree of Spaces may have waiting for the owner at
/// once. Each is a card the owner has to answer and a record on disk.
pub const WAITING_PER_TREE: usize = 8;

/// Longest name of a public TCP share, in bytes.
const MAX_NAME: usize = 200;

/// How often the daemon renews its TCP shares' leases on the relay (the
/// relay closes a port whose lease lapses: a crashed daemon or a computer
/// cut off loses its ports within the lease).
pub const TCP_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(3 * 60);

use crate::runtime::{Incarnation, Runtime, ShareRun};
use crate::{Error, Result};

mod confirm;
mod routes;
pub use routes::{EDGE_JOIN_WAIT, PENDING_TTL, budget, utc_day, waiting_for};

/// A Space port the gateway reaches through a daemon forward.
struct SpaceForward {
    forward_id: String,
    base: String,
    /// The run of the Space it leads to: it is not used for another.
    run: ShareRun,
}

/// A share being made. Its port into the Space stays open and its place
/// among the TCP shares of its tree stays taken until this is dropped:
/// the share is in the store by then, or it failed or was cancelled and
/// leaves nothing open.
struct Opening<'a> {
    hub: &'a ShareHub,
    rt: &'a Runtime,
    handle: String,
}

impl Drop for Opening<'_> {
    fn drop(&mut self) {
        let was = self.hub.opening.lock().unwrap().remove(&self.handle);
        if let Some((target, _)) = was {
            self.hub.release_target(self.rt, &target);
        }
    }
}

/// The Spaces a share depends on (where it leads, and whose agent asked),
/// as they were when it was asked for.
struct Parties(Vec<(String, Incarnation)>);

impl Parties {
    fn of(rt: &Runtime, target: &Target, origin: Option<&str>) -> Self {
        let target = match target {
            Target::SpacePort { space, .. } => Some(space.as_str()),
            _ => None,
        };
        Self(
            target
                .into_iter()
                .chain(origin)
                .map(|key| (key.to_string(), rt.space_mark(key)))
                .collect(),
        )
    }

    /// Refuses when one of them was deleted, or deleted and created again
    /// under its name: nobody agreed to share that one.
    async fn check(&self, rt: &Runtime) -> Result<()> {
        for (key, was) in &self.0 {
            if rt.space_replaced(key, was).await {
                return Err(Error::NotFound(format!(
                    "not shared: the Space {key} was deleted meanwhile"
                )));
            }
        }
        Ok(())
    }
}

/// Times a forward is made again when the Space stops or boots meanwhile.
const FORWARD_TRIES: usize = 3;

/// The daemon's shares.
pub struct ShareHub {
    home: PathBuf,
    store: Arc<ShareStore>,
    audit: Arc<AuditFile>,
    space_forwards: Mutex<HashMap<(String, u16), SpaceForward>>,
    /// The shares being made, by handle: the target, and whether it is a
    /// public TCP share. Locked after `space_forwards`, before the store.
    opening: Mutex<HashMap<String, (Target, bool)>>,
    /// Guards the side files (waiting shares, settings).
    side: Mutex<()>,
    /// This hub, for work it hands to background tasks.
    me: std::sync::Weak<ShareHub>,
    /// The owner's clouds, for the host and edge routes.
    #[cfg(feature = "byoc")]
    cloud: Arc<cua_byoc::cloud_shares::CloudShares>,
    // Held only to keep the gateway running (dropping it stops it); the gateway
    // starts only on Unix today.
    #[cfg_attr(not(unix), allow(dead_code))]
    gateway: Mutex<Option<GatewayHandle>>,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

/// The hash-chained share audit: `<cua home>/share/audit.jsonl`.
pub struct AuditFile {
    log: cua_spaces::audit::AuditLog,
}

impl cua_share::AuditSink for AuditFile {
    fn record(&self, principal: &str, action: &str, handle: &str, detail: &str) {
        if let Err(e) = self.log.append(principal, action, handle, detail) {
            tracing::warn!(error = %e, "share audit write failed");
        }
    }
}

/// What a create asked for, after the surface parsed its input.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CreateShare {
    /// The target (paths absolute).
    pub target: Target,
    /// Who may open it.
    pub access: Access,
    /// Lifetime; public shares default to one hour.
    pub ttl: Option<Duration>,
    /// A name for lists.
    pub name: Option<String>,
    /// A public TCP share (a raw TCP service such as a game server) instead
    /// of an HTTP link. Needs a Space port, public access and the
    /// experiment.
    pub tcp: Option<TcpRequest>,
    /// The Space asking, when an agent in it asks through its spawn
    /// channel: the target must be in its own tree, and the share ends with
    /// it.
    pub origin: Option<String>,
}

/// What a public TCP share asks for.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TcpRequest {
    /// SRV service (`minecraft`): also a name people can type instead of
    /// the port.
    pub service: Option<String>,
    /// `auto` (or empty), `host`, `edge` or `relay`.
    #[serde(default)]
    pub route: String,
    /// Who may connect (CIDRs); `None` or empty: the settings' default.
    #[serde(default)]
    pub allow: Option<Vec<String>>,
    /// Drop Minecraft Java connections that did not dial the address.
    #[serde(default)]
    pub check_host: bool,
    /// The owner agrees now to the share edge the route needs (ignored
    /// when a Space asks).
    #[serde(default)]
    pub consent: bool,
}

/// The outcome of opening a link once.
#[derive(Clone, Debug)]
pub struct CheckResult {
    /// HTTP status.
    pub status: u16,
    /// 2xx.
    pub ok: bool,
    /// `link` or `local`.
    pub via: String,
    /// A human line.
    pub detail: String,
}

struct Resolver {
    rt: Runtime,
    hub: std::sync::Weak<ShareHub>,
}

impl UpstreamResolver for Resolver {
    fn resolve_space<'a>(
        &'a self,
        space: &'a str,
        port: u16,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<String, String>> + Send + 'a>> {
        Box::pin(async move {
            let Some(hub) = self.hub.upgrade() else {
                return Err("the daemon is shutting down".to_string());
            };
            hub.space_base(&self.rt, space, port)
                .await
                .map_err(|e| e.to_string())
        })
    }
}

fn env_f64(name: &str) -> Option<f64> {
    std::env::var(name)
        .ok()?
        .trim()
        .parse()
        .ok()
        .filter(|v: &f64| *v > 0.0)
}

impl ShareHub {
    /// Opens the records under `<home>/share`.
    pub fn open(home: &std::path::Path) -> Result<Arc<Self>> {
        let dir = home.join("share");
        let store = ShareStore::open(dir.join("shares.json"))
            .map_err(|e| Error::Internal(e.to_string()))?;
        let audit = Arc::new(AuditFile {
            log: cua_spaces::audit::AuditLog::new(dir.join("audit.jsonl")),
        });
        Ok(Arc::new_cyclic(|me| Self {
            home: home.to_path_buf(),
            store: Arc::new(store),
            audit,
            space_forwards: Mutex::new(HashMap::new()),
            opening: Mutex::new(HashMap::new()),
            side: Mutex::new(()),
            me: me.clone(),
            #[cfg(feature = "byoc")]
            cloud: Arc::new(cua_byoc::cloud_shares::CloudShares::builtin(home)),
            gateway: Mutex::new(None),
            tasks: Mutex::new(Vec::new()),
        }))
    }

    /// The gateway socket.
    pub fn socket(&self) -> PathBuf {
        self.home.join("share").join("gateway.sock")
    }

    /// Starts the gateway on its socket and the TTL sweep. A socket another
    /// daemon already serves is left alone (this daemon then has no shares).
    pub async fn start(self: &Arc<Self>, rt: &Runtime) -> Result<()> {
        let mut cfg = GatewayConfig::default();
        if let Some(v) = env_f64("CUA_SHARE_PUBLIC_RPS") {
            cfg.public_rps = v;
        }
        if let Some(v) = env_f64("CUA_SHARE_PUBLIC_BURST") {
            cfg.public_burst = v;
        }
        let gw = Arc::new(Gateway::new(
            self.store.clone(),
            Arc::new(Resolver {
                rt: rt.clone(),
                hub: Arc::downgrade(self),
            }),
            self.audit.clone(),
            cfg,
        ));
        #[cfg(unix)]
        {
            let handle = gw
                .serve_unix(&self.socket())
                .await
                .map_err(|e| Error::Internal(format!("share gateway: {e}")))?;
            *self.gateway.lock().unwrap() = Some(handle);
        }
        #[cfg(not(unix))]
        let _ = gw;
        let home_id = crate::DirIdentity::capture(&self.home);
        let hub = Arc::downgrade(self);
        let rt2 = rt.clone();
        let sweep_task = tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(15));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                let Some(hub) = hub.upgrade() else { return };
                if !home_id.is_intact(&hub.home) {
                    continue;
                }
                hub.sweep(&rt2);
                hub.sweep_tcp(&rt2).await;
            }
        });
        let hub = Arc::downgrade(self);
        let rt = rt.clone();
        let keepalive_task = tokio::spawn(async move {
            let mut tick = tokio::time::interval(TCP_KEEPALIVE_INTERVAL);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                let Some(hub) = hub.upgrade() else { return };
                if !home_id.is_intact(&hub.home) {
                    continue;
                }
                hub.keepalive_tcp(&rt).await;
            }
        });
        self.tasks
            .lock()
            .unwrap()
            .extend([sweep_task, keepalive_task]);
        Ok(())
    }

    /// Stops the gateway and aborts the background sweep and TCP keep-alive
    /// tasks without waiting.
    pub fn abort_tasks(&self) {
        let gateway = self.gateway.lock().unwrap().take();
        let tasks: Vec<_> = self.tasks.lock().unwrap().drain(..).collect();
        drop(gateway);
        for t in tasks {
            t.abort();
        }
    }

    /// Stops the gateway and aborts and awaits the background sweep and TCP
    /// keep-alive tasks.
    pub async fn stop_tasks(&self) {
        let gateway = self.gateway.lock().unwrap().take();
        let tasks: Vec<_> = self.tasks.lock().unwrap().drain(..).collect();
        for t in &tasks {
            t.abort();
        }
        if let Some(gateway) = gateway {
            gateway.stop().await;
        }
        for t in tasks {
            let _ = t.await;
        }
    }

    /// Ends shares whose Space, or whose asking Space, is gone, and those
    /// that wait for the owner. (A deleted Space ends its shares through
    /// [`ShareHub::stop_space`]; this catches what that missed: a Space that
    /// was deleted while the daemon was down or by another process, also when
    /// a new Space has its name by now.)
    pub async fn sweep_tcp(&self, rt: &Runtime) {
        if !self.home.is_dir() {
            return;
        }
        let waiting = self.pending().into_iter().map(|p| p.share);
        for s in self.store.list().into_iter().chain(waiting) {
            if self.orphaned(rt, &s).await {
                if !self.home.is_dir() {
                    return;
                }
                let _ = self.take_pending_share(&s.handle);
                let removed = self.store.remove_where(|o| o.handle == s.handle);
                for r in &removed {
                    self.audit_record("system", "stop", r);
                    self.release_forward(rt, r);
                    self.release_tcp(rt, r).await;
                }
            }
        }
        let allowed = cua_share::route::ShareSettings::read(&self.home)
            .map(|s| s.always_allow_spaces)
            .unwrap_or_default();
        for space in allowed {
            if rt.space_gone_since(&space, cua_share::now_ms()).await {
                self.ask_again(&space);
            }
        }
    }

    /// Whether the Space `s` leads into, or the one whose agent made it, is
    /// gone or was replaced since.
    async fn orphaned(&self, rt: &Runtime, s: &Share) -> bool {
        if let Target::SpacePort { space, .. } = &s.target
            && rt.space_gone_since(space, s.created_ms).await
        {
            return true;
        }
        match &s.origin {
            Some(origin) => rt.space_gone_since(origin, s.created_ms).await,
            None => false,
        }
    }

    /// Ends the shares whose time is up.
    pub fn sweep(&self, rt: &Runtime) {
        if !self.home.is_dir() {
            return;
        }
        let gone = self.store.purge_expired(cua_share::now_ms());
        for s in &gone {
            self.audit_record("system", "expired", s);
            self.release_forward(rt, s);
        }
        self.spawn_release_tcp(rt, &gone);
    }

    fn audit_record(&self, principal: &str, action: &str, s: &Share) {
        use cua_share::AuditSink as _;
        self.audit
            .record(principal, action, &s.handle, &audit_detail(s));
    }

    /// The loopback base of `space`'s `port` in the run it has now. A forward
    /// into an earlier run is closed, not used: the host port it leads to may
    /// be another program's by now.
    async fn space_base(&self, rt: &Runtime, space: &str, port: u16) -> Result<String> {
        let key = (space.to_string(), port);
        for _ in 0..FORWARD_TRIES {
            let run = match rt.share_run_on(space).await {
                Ok(run) => run,
                Err(e) => {
                    self.close_forwards(rt, space);
                    return Err(e);
                }
            };
            if let Some(base) = self.forward_into(rt, &key, &run) {
                return Ok(base);
            }
            let info = rt.forward(space, port).await?;
            let Some(base) = info
                .local_addr
                .as_ref()
                .map(|a| format!("http://{a}"))
                .or_else(|| info.url.clone())
            else {
                let _ = rt.close_forward(&info.id);
                return Err(Error::Internal("the port forward has no address".into()));
            };
            // It stopped or booted again meanwhile: this may lead nowhere.
            if rt.share_run(space) != run {
                let _ = rt.close_forward(&info.id);
                continue;
            }
            if let Some(first) = self.forward_into(rt, &key, &run) {
                // Lost a race: keep the first forward, close ours.
                let _ = rt.close_forward(&info.id);
                return Ok(first);
            }
            let mut held = self.space_forwards.lock().unwrap();
            // The share may have ended while this was opened. Asked under the
            // lock its end takes to close the forward, so one of the two does.
            if !self.port_wanted(space, port) {
                drop(held);
                let _ = rt.close_forward(&info.id);
                return Err(Error::NotFound(format!(
                    "port {port} of {space} is not shared any more"
                )));
            }
            let replaced = held.insert(
                key,
                SpaceForward {
                    forward_id: info.id,
                    base: base.clone(),
                    run,
                },
            );
            drop(held);
            if let Some(f) = replaced {
                let _ = rt.close_forward(&f.forward_id);
            }
            return Ok(base);
        }
        Err(Error::Internal(format!(
            "{space} kept restarting; try again once it runs"
        )))
    }

    /// The base of the forward held for `key` when it leads into `run`. One
    /// that leads into another run is closed.
    fn forward_into(&self, rt: &Runtime, key: &(String, u16), run: &ShareRun) -> Option<String> {
        let mut g = self.space_forwards.lock().unwrap();
        let held = g.get(key)?;
        if held.run == *run {
            return Some(held.base.clone());
        }
        if let Some(old) = g.remove(key) {
            let _ = rt.close_forward(&old.forward_id);
        }
        None
    }

    /// Closes the forwards into the Space `key` (it stops, boots again or is
    /// gone). The next visit to a share of it makes a new one.
    pub(crate) fn close_forwards(&self, rt: &Runtime, key: &str) {
        self.space_forwards.lock().unwrap().retain(|(space, _), f| {
            let keep = space != key;
            if !keep {
                let _ = rt.close_forward(&f.forward_id);
            }
            keep
        });
    }

    /// Whether a share, or one being made, leads to `port` of `space`.
    fn port_wanted(&self, space: &str, port: u16) -> bool {
        let leads = |t: &Target| matches!(t, Target::SpacePort { space: s, port: p } if s == space && *p == port);
        // The shares being made first: one moves from there to the store.
        self.opening.lock().unwrap().values().any(|(t, _)| leads(t))
            || self.store.list().iter().any(|s| leads(&s.target))
    }

    /// Closes the forward of `s` when no other share uses it.
    fn release_forward(&self, rt: &Runtime, s: &Share) {
        self.release_target(rt, &s.target);
    }

    /// Closes the forward to `target` when no share uses it.
    fn release_target(&self, rt: &Runtime, target: &Target) {
        let Target::SpacePort { space, port } = target else {
            return;
        };
        let mut held = self.space_forwards.lock().unwrap();
        if self.port_wanted(space, *port) {
            return;
        }
        if let Some(f) = held.remove(&(space.clone(), *port)) {
            let _ = rt.close_forward(&f.forward_id);
        }
    }

    /// Starts making the share `handle` ([`Opening`]). A public TCP one
    /// takes its place in its tree here, so shares made at the same time
    /// cannot pass [`TCP_SHARES_PER_TREE`] together.
    fn open_share<'a>(
        &'a self,
        rt: &'a Runtime,
        handle: &str,
        target: &Target,
        tcp: bool,
    ) -> Result<Opening<'a>> {
        let mut opening = self.opening.lock().unwrap();
        if tcp {
            self.check_tree_room(rt, &opening, target)?;
        }
        opening.insert(handle.to_string(), (target.clone(), tcp));
        Ok(Opening {
            hub: self,
            rt,
            handle: handle.to_string(),
        })
    }

    /// Puts a finished share in the store, live from here on, and ends it
    /// again if a Space it depends on was deleted while it was made: that
    /// deletion ended the shares it found, and this was not one yet.
    async fn go_live(
        &self,
        rt: &Runtime,
        share: &Share,
        parties: &Parties,
        principal: &str,
        action: &str,
    ) -> Result<()> {
        if let Err(e) = self.store.add(share.clone()) {
            self.release_tcp(rt, share).await;
            return Err(Error::Internal(e.to_string()));
        }
        self.audit_record(principal, action, share);
        let Err(e) = parties.check(rt).await else {
            return Ok(());
        };
        for s in &self.store.remove_where(|s| s.handle == share.handle) {
            self.audit_record("system", "stop", s);
            self.release_forward(rt, s);
            self.release_tcp(rt, s).await;
        }
        for (key, was) in &parties.0 {
            if rt.space_replaced(key, was).await {
                self.ask_again(key);
            }
        }
        Err(e)
    }

    /// Shares the target and returns the share with its link. A team or
    /// public share goes live only once the user confirmed it here
    /// ([`confirm::ask`]), whoever called.
    pub async fn create(&self, rt: &Runtime, req: CreateShare) -> Result<Share> {
        if req.tcp.is_some() {
            return self.create_tcp(rt, req, None).await;
        }
        let ttl = match (req.access, req.ttl) {
            (_, Some(t)) => Some(check_ttl(t).map_err(|e| Error::InvalidArgument(e.to_string()))?),
            (Access::Public, None) => Some(cua_share::DEFAULT_PUBLIC_TTL),
            _ => None,
        };
        let target = self.validate_target(rt, req.target).await?;
        if let Some(origin) = &req.origin {
            self.check_origin(rt, origin, &target).await?;
        }
        let parties = Parties::of(rt, &target, req.origin.as_deref());
        let ctx = crate::share_link::LinkContext::resolve(rt, &self.home).await?;
        let teams = if req.access == Access::Team {
            ctx.owner_teams().await?
        } else {
            Vec::new()
        };
        if req.access != Access::Private {
            let from = req.origin.as_deref();
            confirm::ask(rt, confirm::web_reason(&target, req.access, ttl, from)).await?;
            // The prompt can stay open for minutes: what goes live is what
            // it named.
            if self.validate_target(rt, target.clone()).await? != target {
                return Err(Error::PermissionDenied(format!(
                    "not shared: {} changed while you were asked; share it again",
                    target.describe()
                )));
            }
            parties.check(rt).await?;
        }
        let key = if req.access == Access::Public {
            random_hex(cua_share::TOKEN_LEN / 2)
        } else {
            random_hex(cua_share::ID_LEN / 2)
        };
        let url = ctx.link(&key, req.access);
        let now = cua_share::now_ms();
        let share = Share {
            handle: format!("share-{}", random_hex(6)),
            key,
            name: req.name.filter(|n| !n.trim().is_empty()),
            target,
            access: req.access,
            owner: Owner {
                account: ctx.owner_account.clone(),
                email: ctx.owner_email.clone(),
            },
            teams,
            created_ms: now,
            expires_ms: ttl.map(|t| now + t.as_millis() as u64),
            url,
            tcp: None,
            origin: req.origin.clone(),
            waiting: None,
        };
        let _opening = self.open_share(rt, &share.handle, &share.target, false)?;
        if let Target::SpacePort { space, port } = &share.target {
            // Fail now, not on the first visit, when the port is unreachable.
            self.space_base(rt, space, *port).await?;
        }
        let principal = match &share.origin {
            Some(origin) => format!("{} (agent in {origin})", ctx.principal()),
            None => ctx.principal(),
        };
        self.go_live(rt, &share, &parties, &principal, "create")
            .await?;
        Ok(share)
    }

    /// A Space asking through its channel may only share a port of a Space
    /// in its own tree (itself or a child it made, at any depth).
    async fn check_origin(&self, rt: &Runtime, origin: &str, target: &Target) -> Result<()> {
        let Target::SpacePort { space, .. } = target else {
            return Err(Error::PermissionDenied(
                "an agent in a Space can only share a port of its own Space or its children".into(),
            ));
        };
        let origin = rt.resolve_key(origin).await?;
        if space == &origin {
            return Ok(());
        }
        let mut at = space.clone();
        // Walk up from the target to the root: the asking Space must be on
        // the way. Bounded by the tree's depth limit.
        for _ in 0..16 {
            let parent = rt
                .spaces()
                .registry()
                .meta(&at)
                .and_then(|m| m.parent.clone());
            match parent {
                Some(p) if p == origin => return Ok(()),
                Some(p) => at = p,
                None => break,
            }
        }
        // Same answer as a Space that does not exist.
        Err(Error::NotFound(format!(
            "no Space {space:?} among this Space's children"
        )))
    }

    /// Whether one more public TCP share may be made: the share settings,
    /// which say who may connect and through where, and the data moved today
    /// can be read, and the tree has at most [`TCP_SHARES_PER_TREE`].
    fn check_tree_cap(&self, rt: &Runtime, target: &Target) -> Result<()> {
        cua_share::route::ShareSettings::read(&self.home)?;
        self.usage()?;
        self.check_tree_room(rt, &self.opening.lock().unwrap(), target)
    }

    /// Whether the tree of `target` has room for one more public TCP share,
    /// counting those being made (`opening`).
    fn check_tree_room(
        &self,
        rt: &Runtime,
        opening: &HashMap<String, (Target, bool)>,
        target: &Target,
    ) -> Result<()> {
        let Target::SpacePort { space, .. } = target else {
            return Ok(());
        };
        let root = tree_root(rt.spaces(), space);
        let shares = self.store.list();
        let live = shares
            .iter()
            .filter(|s| s.tcp.is_some())
            .map(|s| (&s.handle, &s.target));
        let making = opening
            .iter()
            .filter(|(_, (_, tcp))| *tcp)
            .map(|(handle, (target, _))| (handle, target));
        // By handle: one that just went live is in both.
        let in_tree = live
            .chain(making)
            .filter(|(_, t)| match t {
                Target::SpacePort { space, .. } => tree_root(rt.spaces(), space) == root,
                _ => false,
            })
            .map(|(handle, _)| handle)
            .collect::<HashSet<_>>()
            .len();
        if in_tree >= TCP_SHARES_PER_TREE {
            return Err(Error::HostCapacity(format!(
                "this tree of Spaces already has {in_tree} public TCP shares (the limit is {TCP_SHARES_PER_TREE}); stop one first"
            )));
        }
        Ok(())
    }

    /// Whether an agent of `target`'s tree may leave one more share waiting
    /// for the owner in `pending` ([`WAITING_PER_TREE`]).
    fn check_waiting_cap(&self, rt: &Runtime, pending: &[Share], target: &Target) -> Result<()> {
        let Target::SpacePort { space, .. } = target else {
            return Ok(());
        };
        let root = tree_root(rt.spaces(), space);
        let waiting = pending
            .iter()
            .filter(|s| s.origin.is_some())
            .filter(|s| match &s.target {
                Target::SpacePort { space, .. } => tree_root(rt.spaces(), space) == root,
                _ => false,
            })
            .count();
        if waiting >= WAITING_PER_TREE {
            return Err(Error::HostCapacity(format!(
                "this tree of Spaces already has {waiting} shares waiting for the owner (the limit is {WAITING_PER_TREE}); withdraw one or wait for an answer"
            )));
        }
        Ok(())
    }

    async fn validate_target(&self, rt: &Runtime, target: Target) -> Result<Target> {
        match target {
            Target::Port { port } => {
                if port == 0 {
                    return Err(Error::InvalidArgument("port must be 1-65535".into()));
                }
                Ok(Target::Port { port })
            }
            Target::SpacePort { space, port } => {
                if port == 0 {
                    return Err(Error::InvalidArgument("port must be 1-65535".into()));
                }
                // The qualified ref, so a deleted Space ends exactly its shares.
                let key = rt.resolve_key(&space).await?;
                Ok(Target::SpacePort { space: key, port })
            }
            Target::File { path } | Target::Dir { path } => {
                if !path.is_absolute() {
                    return Err(Error::InvalidArgument(
                        "the path must be absolute (the client resolves it)".into(),
                    ));
                }
                let real = std::fs::canonicalize(&path)
                    .map_err(|e| Error::InvalidArgument(format!("{}: {e}", path.display())))?;
                let meta = std::fs::metadata(&real)
                    .map_err(|e| Error::InvalidArgument(format!("{}: {e}", real.display())))?;
                if meta.is_dir() {
                    Ok(Target::Dir { path: real })
                } else if meta.is_file() {
                    Ok(Target::File { path: real })
                } else {
                    Err(Error::InvalidArgument(format!(
                        "{} is neither a regular file nor a folder",
                        real.display()
                    )))
                }
            }
        }
    }

    /// Active shares, newest first.
    pub fn list(&self) -> Vec<Share> {
        let now = cua_share::now_ms();
        let mut v: Vec<Share> = self
            .store
            .list()
            .into_iter()
            .filter(|s| !s.expired(now))
            .chain(self.pending().into_iter().map(|p| p.share))
            .collect();
        v.sort_by_key(|s| std::cmp::Reverse(s.created_ms));
        v
    }

    /// Active shares a Space's agent made (its channel lists only these).
    pub fn list_from(&self, origin: &str) -> Vec<Share> {
        self.list()
            .into_iter()
            .filter(|s| s.origin.as_deref() == Some(origin))
            .collect()
    }

    /// One share by handle or unique name.
    pub fn find(&self, id: &str) -> Result<Share> {
        pick(id, self.store.list())
    }

    /// Stops one share (by id or name) or all of them.
    pub fn stop(&self, rt: &Runtime, id: Option<&str>, all: bool) -> Result<Vec<Share>> {
        if all {
            for p in self.pending() {
                let _ = self.deny(&p.share.handle);
            }
        }
        let gone = if all {
            self.store.remove_where(|_| true)
        } else {
            let id = id.ok_or_else(|| Error::InvalidArgument("say which share to stop".into()))?;
            let waiting: Vec<Share> = self.pending().into_iter().map(|p| p.share).collect();
            let mut shares = self.store.list();
            shares.extend(waiting.iter().cloned());
            let handle = pick(id, shares)?.handle;
            // A share still waiting for the owner just goes away.
            if waiting.iter().any(|s| s.handle == handle) {
                return Ok(vec![self.deny(&handle)?]);
            }
            self.store.remove_where(|s| s.handle == handle)
        };
        for s in &gone {
            self.audit_record("user", "stop", s);
            self.release_forward(rt, s);
        }
        self.spawn_release_tcp(rt, &gone);
        Ok(gone)
    }

    /// Ends the public side of `shares` (TCP shares) in the background.
    fn spawn_release_tcp(&self, rt: &Runtime, shares: &[Share]) {
        let tcp: Vec<Share> = shares.iter().filter(|s| s.tcp.is_some()).cloned().collect();
        if tcp.is_empty() {
            return;
        }
        let Some(hub) = self.me.upgrade() else { return };
        let rt = rt.clone();
        tokio::spawn(async move {
            for s in tcp {
                hub.release_tcp(&rt, &s).await;
            }
        });
    }

    /// Stops shares a Space's agent made: one (by id or name) or all.
    /// Shares made by anyone else are "not found" to it.
    pub fn stop_from(
        &self,
        rt: &Runtime,
        origin: &str,
        id: Option<&str>,
        all: bool,
    ) -> Result<Vec<Share>> {
        let mine = self.list_from(origin);
        let handles: Vec<String> = if all {
            mine.iter().map(|s| s.handle.clone()).collect()
        } else {
            let id = id.ok_or_else(|| Error::InvalidArgument("say which share to stop".into()))?;
            let hit: Vec<&Share> = mine
                .iter()
                .filter(|s| s.handle == id || s.name.as_deref() == Some(id))
                .collect();
            match hit.as_slice() {
                [one] => vec![one.handle.clone()],
                [] => {
                    return Err(Error::NotFound(format!("no share {id} made in this Space")));
                }
                _ => {
                    return Err(Error::InvalidArgument(format!(
                        "{id:?} names several shares; use the id"
                    )));
                }
            }
        };
        let mut withdrawn = Vec::new();
        for p in self.pending() {
            if handles.contains(&p.share.handle) {
                withdrawn.extend(self.take_pending_share(&p.share.handle));
            }
        }
        let mut gone = self.store.remove_where(|s| handles.contains(&s.handle));
        for s in &gone {
            self.audit_record(&format!("agent in {origin}"), "stop", s);
            self.release_forward(rt, s);
        }
        self.spawn_release_tcp(rt, &gone);
        for s in &withdrawn {
            self.audit_record(&format!("agent in {origin}"), "withdraw", s);
        }
        gone.extend(withdrawn);
        Ok(gone)
    }

    /// Ends the shares that point into the Space `key` (it was deleted) and
    /// the ones its agents made, wherever those lead. A new Space of its name
    /// has to ask before it shares.
    pub fn stop_space(&self, rt: &Runtime, key: &str) {
        for p in self.pending() {
            let into = matches!(&p.share.target, Target::SpacePort { space, .. } if space == key)
                || p.share.origin.as_deref() == Some(key);
            if into {
                let _ = self.take_pending_share(&p.share.handle);
            }
        }
        let gone = self.store.remove_where(|s| {
            matches!(&s.target, Target::SpacePort { space, .. } if space == key)
                || s.origin.as_deref() == Some(key)
        });
        for s in &gone {
            self.audit_record("system", "stop", s);
            self.release_forward(rt, s);
        }
        self.spawn_release_tcp(rt, &gone);
        self.close_forwards(rt, key);
        self.ask_again(key);
    }

    /// Opens the share's link once, as its owner would.
    pub async fn check(&self, rt: &Runtime, id: &str, path: &str) -> Result<CheckResult> {
        let share = self.find(id)?;
        let rel = path.trim_start_matches('/');
        let link = format!("{}{}", share.url, rel);
        if let Ok(ctx) = crate::share_link::LinkContext::resolve(rt, &self.home).await {
            let bearer = if share.access == Access::Public {
                None
            } else {
                Some(ctx.access_token().await?)
            };
            match ctx
                .client
                .open_link(&link, bearer.as_deref(), 1 << 20)
                .await
            {
                Ok(p) => {
                    let ok = (200..300).contains(&p.status);
                    return Ok(CheckResult {
                        status: p.status,
                        ok,
                        via: "link".into(),
                        detail: format!(
                            "HTTP {} {} ({} bytes)",
                            p.status,
                            if p.content_type.is_empty() {
                                "-"
                            } else {
                                &p.content_type
                            },
                            p.bytes
                        ),
                    });
                }
                Err(e) => {
                    return Ok(CheckResult {
                        status: 0,
                        ok: false,
                        via: "link".into(),
                        detail: format!("could not open the link: {e}"),
                    });
                }
            }
        }
        // No relay account on this daemon: ask the gateway directly, as the owner.
        let pq = if share.access == Access::Public {
            format!("/share/pub/{}/{rel}", share.key)
        } else {
            format!("/share/{}/{rel}", share.key)
        };
        let caller = cua_share::Caller {
            account: share.owner.account.clone(),
            email: share.owner.email.clone(),
            role: "owner".into(),
            via: "local".into(),
            ..Default::default()
        };
        #[cfg(unix)]
        let r = cua_share::probe_unix(&self.socket(), &pq, Some(&caller)).await;
        #[cfg(not(unix))]
        let r: std::result::Result<cua_share::Probe, String> = {
            let _ = (&pq, &caller);
            Err("checking a link on this machine is not available on Windows yet; open the link from another device to check it".into())
        };
        Ok(match r {
            Ok(p) => CheckResult {
                status: p.status,
                ok: (200..300).contains(&p.status),
                via: "local".into(),
                detail: format!(
                    "HTTP {} {} ({} bytes), checked on this machine only",
                    p.status, p.content_type, p.bytes
                ),
            },
            Err(e) => CheckResult {
                status: 0,
                ok: false,
                via: "local".into(),
                detail: e,
            },
        })
    }
}

/// The audit line of a share: access and target, and for a TCP share its
/// route, address and allowlist.
fn audit_detail(s: &Share) -> String {
    let mut d = format!("{} {}", s.access.as_str(), s.target.describe());
    if let Some(t) = &s.tcp {
        d.push_str(&format!(" route={} address={}", t.route, t.address));
        if let Some(c) = &t.cloud {
            d.push_str(&format!(" cloud={c}"));
        }
        if !t.allow.is_empty() {
            d.push_str(&format!(" allow={}", t.allow.join(",")));
        }
    }
    if let Some(w) = &s.waiting {
        d.push_str(&format!(" waiting={}", w.reason));
    }
    d
}

/// The root of the tree of Spaces `id` is in (itself when it has no
/// parent): the record's `root`, else its `cua.root` label (a child placed
/// elsewhere), else the top of its parent chain.
fn tree_root(spaces: &cua_spaces::Spaces, id: &str) -> String {
    let meta = spaces.registry().meta(id);
    if let Some(root) = meta.as_ref().and_then(|m| m.root.clone()) {
        return root;
    }
    if let Some(root) = meta
        .as_ref()
        .and_then(|m| m.labels.get("cua.root").cloned())
    {
        return root;
    }
    let mut at = id.to_owned();
    for _ in 0..16 {
        match spaces.registry().meta(&at).and_then(|m| m.parent.clone()) {
            Some(p) => at = p,
            None => break,
        }
    }
    at
}

/// The rules of a public TCP share that need nothing but the request: the
/// experiment is on, the target is a Space port (never this computer), the
/// port is not an admin or remote-access one, and the share is public.
pub fn check_tcp_request(req: &CreateShare) -> Result<()> {
    if !cua_vmm::experiments::enabled(cua_vmm::experiments::Gate::TcpShares) {
        return Err(Error::Unsupported(
            cua_vmm::experiments::Gate::TcpShares.off_message(),
        ));
    }
    let Target::SpacePort { port, .. } = &req.target else {
        return Err(Error::InvalidArgument(
            "a public TCP share points at a port in a Space (space:<name>:<port>); it never exposes this computer".into(),
        ));
    };
    if REFUSED_TCP_PORTS.contains(port) {
        return Err(Error::InvalidArgument(format!(
            "port {port} is an admin or remote-access port (a shell, desktop, game console or database) and cannot be shared publicly"
        )));
    }
    if req.access != Access::Public {
        return Err(Error::InvalidArgument(
            "a TCP share is public: anyone with the address can connect (add --public)".into(),
        ));
    }
    if req.name.as_ref().is_some_and(|n| n.len() > MAX_NAME) {
        return Err(Error::InvalidArgument(format!(
            "the share's name is at most {MAX_NAME} bytes"
        )));
    }
    if let Some(s) = req.tcp.as_ref().and_then(|t| t.service.as_deref())
        && !(1..=15).contains(&s.len())
    {
        return Err(Error::InvalidArgument(
            "the service name is 1-15 letters (for example minecraft)".into(),
        ));
    }
    Ok(())
}

/// Held by the tests that switch the TCP share experiment, which is one
/// setting for the whole process.
#[cfg(test)]
static GATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The one of `shares` with handle or unique name `id`.
fn pick(id: &str, shares: Vec<Share>) -> Result<Share> {
    if let Some(s) = shares.iter().find(|s| s.handle == id) {
        return Ok(s.clone());
    }
    let mut named: Vec<Share> = shares
        .into_iter()
        .filter(|s| s.name.as_deref() == Some(id))
        .collect();
    match (named.pop(), named.len()) {
        (None, _) => Err(Error::NotFound(format!(
            "no share {id}; `cua share ls` lists them"
        ))),
        (Some(s), 0) => Ok(s),
        (Some(_), more) => Err(Error::InvalidArgument(format!(
            "{id:?} names {} shares; use the id from `cua share ls`",
            more + 1
        ))),
    }
}

#[cfg(test)]
mod tcp_tests {
    use super::*;

    #[test]
    fn the_audit_names_the_route_address_and_allowlist() {
        let mut s = Share {
            handle: "share-1".into(),
            key: "k".into(),
            name: None,
            target: Target::SpacePort {
                space: "local:mc".into(),
                port: 25565,
            },
            access: Access::Public,
            owner: Owner {
                account: "a".into(),
                email: None,
            },
            teams: vec![],
            created_ms: 0,
            expires_ms: None,
            url: String::new(),
            tcp: Some(TcpEndpoint {
                address: "203.0.113.4:26500".into(),
                host: "203.0.113.4".into(),
                port: 26500,
                srv_name: None,
                service: Some("minecraft".into()),
                route: "host".into(),
                cloud: Some("aws".into()),
                route_line: "Through your AWS account".into(),
                allow: vec!["198.51.100.0/24".into()],
                check_host: true,
                max_bytes: 0,
                slot: 26500,
            }),
            origin: None,
            waiting: None,
        };
        let d = audit_detail(&s);
        assert!(
            d.contains("route=host") && d.contains("address=203.0.113.4:26500"),
            "{d}"
        );
        assert!(
            d.contains("cloud=aws") && d.contains("allow=198.51.100.0/24"),
            "{d}"
        );
        s.tcp = None;
        s.waiting = Some(cua_share::Waiting {
            reason: "approval".into(),
            text: String::new(),
            route_line: String::new(),
        });
        assert!(audit_detail(&s).ends_with("waiting=approval"));
    }

    fn req(target: Target, access: Access) -> CreateShare {
        CreateShare {
            target,
            access,
            ttl: None,
            name: None,
            tcp: Some(TcpRequest {
                service: Some("minecraft".into()),
                ..Default::default()
            }),
            origin: None,
        }
    }

    #[tokio::test]
    async fn tcp_shares_are_an_experiment_for_space_ports_only_and_public() {
        let _gate = GATE.lock().await;
        cua_vmm::experiments::set_enabled(cua_vmm::experiments::Gate::TcpShares, Some(false));
        let space = Target::SpacePort {
            space: "local:mc".into(),
            port: 25565,
        };
        let off = check_tcp_request(&req(space.clone(), Access::Public)).unwrap_err();
        assert!(off.to_string().contains("experiment"), "{off}");
        cua_vmm::experiments::set_enabled(cua_vmm::experiments::Gate::TcpShares, Some(true));
        assert!(check_tcp_request(&req(space.clone(), Access::Public)).is_ok());
        assert!(check_tcp_request(&req(Target::Port { port: 25565 }, Access::Public)).is_err());
        assert!(check_tcp_request(&req(space, Access::Private)).is_err());
        for admin in [22, 25575, 3389, 5900] {
            let t = Target::SpacePort {
                space: "local:mc".into(),
                port: admin,
            };
            assert!(
                check_tcp_request(&req(t, Access::Public)).is_err(),
                "{admin}"
            );
        }
        cua_vmm::experiments::set_enabled(cua_vmm::experiments::Gate::TcpShares, None);
    }

    #[tokio::test]
    async fn keepalive_tcp_skips_unchanged_usage_and_deleted_home() {
        let dir = tempfile::tempdir().unwrap();
        let env = dir.path().join("env");
        let home = env.join("home");
        std::fs::create_dir_all(home.join("share")).unwrap();
        let rt = Runtime::new(crate::RuntimeConfig {
            state_dir: Some(home.join("sandboxes")),
            spaces_home: Some(home.join("spaces")),
            ..Default::default()
        })
        .unwrap();
        let hub = ShareHub::open(&home).unwrap();
        hub.keepalive_tcp(&rt).await;
        assert!(!home.join("share").join("usage.json").exists());
        assert!(!home.join("share").join("usage.json.tmp").exists());

        std::fs::remove_dir_all(&env).unwrap();
        hub.sweep(&rt);
        hub.sweep_tcp(&rt).await;
        hub.keepalive_tcp(&rt).await;
        assert!(!env.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stop_tasks_releases_gateway_socket_and_runtime_cycle() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let make_rt = || {
            Runtime::new(crate::RuntimeConfig {
                state_dir: Some(home.join("sandboxes")),
                spaces_home: Some(home.join("spaces")),
                ..Default::default()
            })
            .unwrap()
        };

        let rt = make_rt();
        let base = rt.strong_count();
        assert_eq!(base, 1);
        rt.start_shares(&home).await.unwrap();
        let hub = rt.share_hub().unwrap().clone();
        let sock = hub.socket();
        assert!(std::fs::symlink_metadata(&sock).is_ok());
        assert!(rt.strong_count() > base);

        hub.stop_tasks().await;
        assert!(std::fs::symlink_metadata(&sock).is_err());
        assert_eq!(rt.strong_count(), base);

        let hub_weak = Arc::downgrade(&hub);
        drop(hub);
        drop(rt);
        assert!(hub_weak.upgrade().is_none());

        // A replacement runtime on the same home can bind the gateway socket at once.
        let rt2 = make_rt();
        rt2.start_shares(&home).await.unwrap();
        assert!(tokio::net::UnixStream::connect(&sock).await.is_ok());
        rt2.share_hub().unwrap().abort_tasks();
        assert!(std::fs::symlink_metadata(&sock).is_err());
    }
}

#[cfg(test)]
mod forward_tests {
    use super::*;
    use async_trait::async_trait;
    use cua_sandbox_core::{
        CreateOptions, InstanceStatus, LocalEndpoints, LocalInstance, LocalRuntime, LocalStartSpec,
        LocalSummary, PowerControl, ProviderKind, RuntimeError, Sandboxes,
    };
    use std::collections::{BTreeMap, BTreeSet};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    const KEY: &str = "local:box";
    const PORT: u16 = 8080;

    /// A local runtime whose instances publish [`PORT`] on whatever host
    /// port `at` holds when they boot.
    #[derive(Default)]
    struct Ports {
        at: Mutex<u16>,
        running: Mutex<BTreeSet<String>>,
    }

    impl Ports {
        fn endpoints(&self) -> LocalEndpoints {
            LocalEndpoints {
                host: "127.0.0.1".into(),
                ports: BTreeMap::from([(PORT, *self.at.lock().unwrap())]),
                ..Default::default()
            }
        }

        fn run(&self, name: &str) -> LocalInstance {
            self.running.lock().unwrap().insert(name.into());
            LocalInstance {
                name: name.into(),
                backend: "fake".into(),
                status: InstanceStatus::Running,
                endpoints: self.endpoints(),
            }
        }
    }

    #[async_trait]
    impl LocalRuntime for Ports {
        fn backend(&self) -> String {
            "fake".into()
        }
        async fn start(
            &self,
            spec: &LocalStartSpec,
        ) -> std::result::Result<LocalInstance, RuntimeError> {
            Ok(self.run(&spec.name))
        }
        async fn stop(&self, name: &str) -> std::result::Result<(), RuntimeError> {
            self.running.lock().unwrap().remove(name);
            Ok(())
        }
        async fn suspend(&self, name: &str) -> std::result::Result<(), RuntimeError> {
            self.stop(name).await
        }
        async fn resume(&self, name: &str) -> std::result::Result<LocalInstance, RuntimeError> {
            Ok(self.run(name))
        }
        fn power_control(&self, _: &str) -> Option<PowerControl> {
            Some(PowerControl::Stop)
        }
        async fn list(&self) -> std::result::Result<Vec<LocalSummary>, RuntimeError> {
            Ok(vec![])
        }
        async fn status(&self, name: &str) -> std::result::Result<InstanceStatus, RuntimeError> {
            Ok(match self.running.lock().unwrap().contains(name) {
                true => InstanceStatus::Running,
                false => InstanceStatus::Stopped,
            })
        }
        async fn delete(&self, name: &str) -> std::result::Result<(), RuntimeError> {
            self.stop(name).await
        }
        async fn endpoints(&self, _: &str) -> std::result::Result<LocalEndpoints, RuntimeError> {
            Ok(self.endpoints())
        }
    }

    struct Rig {
        dir: tempfile::TempDir,
        ports: Arc<Ports>,
        rt: Runtime,
        hub: Arc<ShareHub>,
    }

    impl Rig {
        /// The Space [`KEY`], its port answering `first`, and a share of it.
        async fn new() -> Rig {
            // Short: the gateway's socket path has a length limit.
            let dir = tempfile::Builder::new()
                .prefix("cua-sf-")
                .tempdir_in(if cfg!(unix) {
                    PathBuf::from("/tmp")
                } else {
                    std::env::temp_dir()
                })
                .unwrap();
            let ports = Arc::new(Ports::default());
            *ports.at.lock().unwrap() = says("first").await;
            let rt = Runtime::new(crate::RuntimeConfig {
                state_dir: Some(dir.path().join("sandboxes")),
                spaces_home: Some(dir.path().join("spaces")),
                local: Some(ports.clone()),
                providers: Some(vec![]),
                ..Default::default()
            })
            .unwrap();
            let mut o = CreateOptions::new(ProviderKind::Local, "ghcr.io/trycua/linux:24.04");
            o.name = Some("box".into());
            o.spacesd = Some(false);
            o.ports = vec![PORT];
            rt.sandboxes().create(o).await.unwrap();
            rt.start_shares(dir.path()).await.unwrap();
            let hub = rt.share_hub().unwrap().clone();
            // The background sweep runs on the wall clock, so on a busy
            // computer it could end a share in the middle of a test. The
            // tests sweep themselves; none needs the gateway.
            hub.stop_tasks().await;
            let rig = Rig {
                dir,
                ports,
                rt,
                hub,
            };
            rig.share();
            rig
        }

        fn share(&self) {
            let share = Share {
                handle: "share-1".into(),
                key: "k".into(),
                name: None,
                target: Target::SpacePort {
                    space: KEY.into(),
                    port: PORT,
                },
                access: Access::Private,
                owner: Owner {
                    account: "a".into(),
                    email: None,
                },
                teams: vec![],
                created_ms: cua_share::now_ms(),
                expires_ms: None,
                url: String::new(),
                tcp: None,
                origin: None,
                waiting: None,
            };
            self.hub.store.add(share).unwrap();
        }

        /// What a visit to the share reaches.
        async fn visit(&self) -> Result<String> {
            let base = self.hub.space_base(&self.rt, KEY, PORT).await?;
            let addr = base.trim_start_matches("http://").to_string();
            let mut c = tokio::net::TcpStream::connect(addr).await.unwrap();
            let mut out = String::new();
            c.read_to_string(&mut out).await.unwrap();
            Ok(out)
        }

        /// The forwards the hub holds; the runtime has no others.
        fn held(&self) -> usize {
            let held = self.hub.space_forwards.lock().unwrap().len();
            assert_eq!(self.rt.open_forwards(), held, "a forward nobody holds");
            held
        }

        fn target(&self) -> Target {
            Target::SpacePort {
                space: KEY.into(),
                port: PORT,
            }
        }

        /// Takes the share out of the store without ending it.
        fn take(&self) -> Share {
            self.hub.store.remove_where(|_| true).remove(0)
        }

        /// The sandboxes as another process on the same state sees them.
        fn elsewhere(&self) -> Sandboxes {
            Sandboxes::builder()
                .local(self.ports.clone())
                .state_dir(self.dir.path().join("sandboxes"))
                .build()
        }
    }

    /// A loopback server that says `word` to every connection; its port.
    async fn says(word: &'static str) -> u16 {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut c, _)) = l.accept().await {
                let _ = c.write_all(word.as_bytes()).await;
            }
        });
        port
    }

    #[tokio::test]
    async fn a_restarted_space_is_reached_at_its_new_port() {
        let r = Rig::new().await;
        assert_eq!(r.visit().await.unwrap(), "first");
        assert_eq!(r.visit().await.unwrap(), "first");
        assert_eq!(r.held(), 1, "one forward, used again");
        // The old host port still answers: it is another program's now.
        *r.ports.at.lock().unwrap() = says("second").await;
        r.rt.restart(KEY).await.unwrap();
        assert_eq!(r.held(), 0, "closed by the restart itself");
        assert_eq!(r.visit().await.unwrap(), "second");
        assert_eq!(r.hub.list().len(), 1, "the share stays");
    }

    /// A share an agent of one Space made into another: deleting the agent's
    /// Space closes the port it held open into the other one.
    #[tokio::test]
    async fn a_deleted_space_leaves_no_port_open_into_another() {
        let r = Rig::new().await;
        let mut o = CreateOptions::new(ProviderKind::Local, "ghcr.io/trycua/linux:24.04");
        o.name = Some("agent".into());
        o.spacesd = Some(false);
        r.rt.sandboxes().create(o).await.unwrap();
        let mut agents = r.take();
        agents.origin = Some("local:agent".into());
        r.hub.store.add(agents).unwrap();
        assert_eq!(r.visit().await.unwrap(), "first");
        r.hub.sweep_tcp(&r.rt).await;
        assert_eq!(r.held(), 1, "both Spaces are there");
        r.rt.delete("local:agent").await.unwrap();
        assert!(r.hub.list().is_empty());
        assert_eq!(r.held(), 0);
    }

    /// A visit that was under way when its share was stopped.
    #[tokio::test]
    async fn a_late_visit_opens_no_port_for_a_share_that_ended() {
        let r = Rig::new().await;
        r.hub.stop(&r.rt, Some("share-1"), false).unwrap();
        let e = r.visit().await.unwrap_err();
        assert!(e.to_string().contains("not shared any more"), "{e}");
        assert_eq!(r.held(), 0);
    }

    #[tokio::test]
    async fn a_share_that_was_never_made_leaves_no_port_open() {
        let r = Rig::new().await;
        let share = r.take();
        let opening = r
            .hub
            .open_share(&r.rt, &share.handle, &share.target, false)
            .unwrap();
        assert_eq!(r.visit().await.unwrap(), "first");
        assert_eq!(r.held(), 1);
        drop(opening);
        assert_eq!(r.held(), 0);
        // One that was made keeps its port.
        let opening = r
            .hub
            .open_share(&r.rt, &share.handle, &share.target, false)
            .unwrap();
        assert_eq!(r.visit().await.unwrap(), "first");
        r.hub.store.add(share).unwrap();
        drop(opening);
        assert_eq!(r.held(), 1);
    }

    #[tokio::test]
    async fn a_share_of_a_space_deleted_while_it_was_made_does_not_go_live() {
        for again in [false, true] {
            let r = Rig::new().await;
            let share = r.take();
            let parties = Parties::of(&r.rt, &share.target, None);
            let opening = r
                .hub
                .open_share(&r.rt, &share.handle, &share.target, false)
                .unwrap();
            assert_eq!(r.visit().await.unwrap(), "first");
            r.rt.delete(KEY).await.unwrap();
            if again {
                make_elsewhere(&r).await;
            }
            let e = r
                .hub
                .go_live(&r.rt, &share, &parties, "ada", "create")
                .await
                .unwrap_err();
            drop(opening);
            assert!(e.to_string().contains("deleted meanwhile"), "{e}");
            assert!(r.hub.list().is_empty());
            assert_eq!(r.held(), 0);
        }
    }

    #[tokio::test]
    async fn tcp_shares_made_at_once_do_not_pass_the_limit_together() {
        let r = Rig::new().await;
        let open = |handle: &str| r.hub.open_share(&r.rt, handle, &r.target(), true);
        let first = open("share-a").unwrap();
        let _second = open("share-b").unwrap();
        let e = open("share-c").err().expect("one too many");
        assert!(matches!(e, Error::HostCapacity(_)), "{e:?}");
        assert!(r.hub.check_tree_cap(&r.rt, &r.target()).is_err());
        drop(first);
        open("share-c").unwrap();
    }

    fn always_allow(r: &Rig) {
        r.hub
            .edit_settings("user", |s| {
                s.always_allow_spaces = vec![KEY.into(), "cloud:other".into()];
                Ok(())
            })
            .unwrap();
    }

    #[tokio::test]
    async fn leave_to_share_unasked_ends_with_the_space() {
        // Deleted here, then behind the daemon.
        let r = Rig::new().await;
        always_allow(&r);
        r.hub.sweep_tcp(&r.rt).await;
        assert_eq!(r.hub.settings().always_allow_spaces.len(), 2);
        r.rt.delete(KEY).await.unwrap();
        assert_eq!(r.hub.settings().always_allow_spaces, ["cloud:other"]);

        let r = Rig::new().await;
        always_allow(&r);
        r.elsewhere().delete("box").await.unwrap();
        r.hub.sweep_tcp(&r.rt).await;
        assert_eq!(r.hub.settings().always_allow_spaces, ["cloud:other"]);
    }

    /// Says yes, after another Space took the name of the one asked about.
    struct YesAfterSwap(Sandboxes);

    impl cua_spaces::share::ShareConsent for YesAfterSwap {
        fn confirm(&self, _: &str) -> std::result::Result<(), String> {
            tokio::runtime::Handle::current().block_on(async {
                self.0.delete("box").await.unwrap();
                make_box(&self.0).await;
            });
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_yes_does_not_go_to_a_new_space_of_the_same_name() {
        let _gate = GATE.lock().await;
        use cua_vmm::experiments::{Gate, set_enabled};
        set_enabled(Gate::TcpShares, Some(true));
        let r = Rig::new().await;
        let asked = CreateShare {
            target: r.target(),
            access: Access::Public,
            ttl: None,
            name: None,
            tcp: Some(TcpRequest::default()),
            origin: Some(KEY.into()),
        };
        let waiting = r.hub.create(&r.rt, asked).await.unwrap();
        r.rt.spaces()
            .set_share_consent(Some(Arc::new(YesAfterSwap(r.elsewhere()))));
        let e = r.hub.approve(&r.rt, &waiting.handle, true).await;
        set_enabled(Gate::TcpShares, None);
        let e = e.unwrap_err();
        assert!(e.to_string().contains("deleted meanwhile"), "{e}");
        assert!(r.hub.settings().always_allow_spaces.is_empty());
        assert_eq!(r.held(), 0);
    }

    #[tokio::test]
    async fn a_suspended_space_is_not_reached_until_it_runs_again() {
        let r = Rig::new().await;
        assert_eq!(r.visit().await.unwrap(), "first");
        r.rt.suspend(KEY).await.unwrap();
        assert_eq!(r.held(), 0);
        let e = r.visit().await.unwrap_err();
        assert!(e.to_string().contains("not running"), "{e}");
        *r.ports.at.lock().unwrap() = says("second").await;
        r.rt.resume(KEY).await.unwrap();
        assert_eq!(r.visit().await.unwrap(), "second");
    }

    #[tokio::test]
    async fn a_stop_and_start_behind_this_runtime_are_noticed() {
        let r = Rig::new().await;
        assert_eq!(r.visit().await.unwrap(), "first");
        let other = r.elsewhere();
        other.power_off("box").await.unwrap();
        let e = r.visit().await.unwrap_err();
        assert!(e.to_string().contains("not running"), "{e}");
        assert_eq!(r.held(), 0);
        *r.ports.at.lock().unwrap() = says("second").await;
        other.power_on("box").await.unwrap();
        assert_eq!(r.visit().await.unwrap(), "second");
        // Without a visit while it was off.
        *r.ports.at.lock().unwrap() = says("third").await;
        other.restart("box").await.unwrap();
        assert_eq!(r.visit().await.unwrap(), "third");
        assert_eq!(r.held(), 1);
        assert_eq!(r.hub.list().len(), 1, "the share stays");
    }

    /// A loopback web server that answers every request with 200; its port.
    async fn serves_http() -> u16 {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut c, _)) = l.accept().await {
                let mut buf = [0u8; 4096];
                let _ = c.read(&mut buf).await;
                let _ = c
                    .write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
                    )
                    .await;
            }
        });
        port
    }

    /// The status a GET of `url` answers.
    async fn status_of(url: &str) -> u16 {
        let url = url::Url::parse(url).unwrap();
        let at = (url.host_str().unwrap(), url.port().unwrap());
        let mut c = tokio::net::TcpStream::connect(at).await.unwrap();
        let ask = format!(
            "GET {} HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n",
            url.path()
        );
        c.write_all(ask.as_bytes()).await.unwrap();
        let mut out = String::new();
        c.read_to_string(&mut out).await.unwrap();
        out.split_whitespace().nth(1).unwrap().parse().unwrap()
    }

    /// A local public URL of the Space's port, where a web server answers for
    /// the whole test: whatever has the port once the Space let go of it.
    async fn public_url(r: &Rig) -> String {
        let port = serves_http().await;
        *r.ports.at.lock().unwrap() = port;
        r.rt.restart(KEY).await.unwrap();
        r.rt.host_share(
            &format!("http://127.0.0.1:{port}"),
            std::time::Duration::from_secs(60),
            KEY,
            "web",
        )
        .await
        .unwrap()
        .url
    }

    #[tokio::test]
    async fn a_public_url_never_reaches_what_took_a_stopped_spaces_port() {
        let r = Rig::new().await;
        let url = public_url(&r).await;
        assert_eq!(status_of(&url).await, 200);
        r.rt.suspend(KEY).await.unwrap();
        assert_eq!(status_of(&url).await, 503);
        r.rt.resume(KEY).await.unwrap();
        assert_eq!(status_of(&url).await, 200, "back on the same port");
        // Stopped by another process, and a record that wrongly says off.
        r.elsewhere().power_off("box").await.unwrap();
        assert_eq!(status_of(&url).await, 503);
        r.elsewhere().power_on("box").await.unwrap();
        let state = r.rt.sandboxes().state().clone();
        state.set_status("box", "stopped").unwrap();
        assert_eq!(status_of(&url).await, 200);
    }

    #[tokio::test]
    async fn a_public_url_ends_with_the_port_or_the_space_it_was_made_for() {
        let r = Rig::new().await;
        let moved = public_url(&r).await;
        *r.ports.at.lock().unwrap() = says("elsewhere").await;
        r.elsewhere().restart("box").await.unwrap();
        assert_eq!(status_of(&moved).await, 410, "it listens elsewhere now");
        assert_eq!(status_of(&moved).await, 404, "dropped");
        let gone = public_url(&r).await;
        assert_eq!(status_of(&gone).await, 200);
        r.elsewhere().delete("box").await.unwrap();
        assert_eq!(status_of(&gone).await, 410);
    }

    #[tokio::test]
    async fn a_space_created_again_under_the_name_does_not_get_the_shares() {
        let r = Rig::new().await;
        assert_eq!(r.visit().await.unwrap(), "first");
        let other = r.elsewhere();
        other.delete("box").await.unwrap();
        *r.ports.at.lock().unwrap() = says("second").await;
        let mut o = CreateOptions::new(ProviderKind::Local, "ghcr.io/trycua/linux:24.04");
        o.name = Some("box".into());
        o.spacesd = Some(false);
        o.ports = vec![PORT];
        other.create(o).await.unwrap();
        let _ = r.visit().await;
        assert!(r.hub.list().is_empty(), "they ended with the old Space");
    }

    #[tokio::test]
    async fn a_record_that_wrongly_says_off_is_checked_first() {
        let r = Rig::new().await;
        let state = r.rt.sandboxes().state().clone();
        state.set_status("box", "stopped").unwrap();
        assert_eq!(r.visit().await.unwrap(), "first");
    }

    #[tokio::test]
    async fn damaged_settings_refuse_a_new_public_tcp_share() {
        let r = Rig::new().await;
        let target = Target::SpacePort {
            space: KEY.into(),
            port: PORT,
        };
        r.hub.check_tree_cap(&r.rt, &target).unwrap();
        std::fs::write(r.dir.path().join("share/settings.json"), "{ damaged").unwrap();
        let e = r.hub.check_tree_cap(&r.rt, &target).unwrap_err();
        assert!(e.to_string().contains("settings.json"), "{e}");
    }

    /// A new Space `box`, made by another process.
    async fn make_elsewhere(r: &Rig) {
        make_box(&r.elsewhere()).await;
    }

    async fn make_box(sandboxes: &Sandboxes) {
        let mut o = CreateOptions::new(ProviderKind::Local, "ghcr.io/trycua/linux:24.04");
        o.name = Some("box".into());
        o.spacesd = Some(false);
        o.ports = vec![PORT];
        sandboxes.create(o).await.unwrap();
    }

    #[tokio::test]
    async fn the_sweep_ends_shares_of_a_space_deleted_behind_the_daemon() {
        let r = Rig::new().await;
        r.hub.sweep_tcp(&r.rt).await;
        assert_eq!(r.hub.list().len(), 1, "its Space is there");
        // One an agent of the Space made.
        let mut agents = r.hub.store.list().remove(0);
        agents.handle = "share-2".into();
        agents.origin = Some(KEY.into());
        r.hub.store.add(agents).unwrap();
        r.elsewhere().delete("box").await.unwrap();
        r.hub.sweep_tcp(&r.rt).await;
        assert!(r.hub.list().is_empty(), "they ended with the Space");
    }

    #[tokio::test]
    async fn the_sweep_never_hands_a_share_to_a_new_space_of_the_same_name() {
        let r = Rig::new().await;
        r.elsewhere().delete("box").await.unwrap();
        make_elsewhere(&r).await;
        // Made a minute before the Space that has the name now.
        let mut old = r.hub.store.list().remove(0);
        old.handle = "share-old".into();
        old.created_ms -= 60_000;
        old.origin = Some(KEY.into());
        r.hub.store.add(old).unwrap();
        r.hub.sweep_tcp(&r.rt).await;
        assert!(r.hub.store.by_handle("share-old").is_none());
    }

    #[tokio::test]
    async fn an_agent_cannot_leave_shares_waiting_without_end() {
        let _gate = GATE.lock().await;
        use cua_vmm::experiments::{Gate, set_enabled};
        set_enabled(Gate::TcpShares, Some(true));
        let r = Rig::new().await;
        let ask = |port: u16| CreateShare {
            target: Target::SpacePort {
                space: KEY.into(),
                port,
            },
            access: Access::Public,
            ttl: None,
            name: None,
            tcp: Some(TcpRequest::default()),
            origin: Some(KEY.into()),
        };
        let mut refused = 0;
        for port in 8000..8040 {
            refused += usize::from(r.hub.create(&r.rt, ask(port)).await.is_err());
        }
        // Asking again for a port that waits replaces that request.
        let again = r.hub.create(&r.rt, ask(8000)).await;
        set_enabled(Gate::TcpShares, None);
        assert_eq!((r.hub.pending().len(), refused), (8, 32));
        again.unwrap();
    }

    #[tokio::test]
    async fn a_share_that_waits_is_stopped_by_its_name() {
        let _gate = GATE.lock().await;
        use cua_vmm::experiments::{Gate, set_enabled};
        set_enabled(Gate::TcpShares, Some(true));
        let r = Rig::new().await;
        let asked = r
            .hub
            .create(
                &r.rt,
                CreateShare {
                    target: Target::SpacePort {
                        space: KEY.into(),
                        port: 8000,
                    },
                    access: Access::Public,
                    ttl: None,
                    name: Some("game".into()),
                    tcp: Some(TcpRequest::default()),
                    origin: Some(KEY.into()),
                },
            )
            .await;
        set_enabled(Gate::TcpShares, None);
        let handle = asked.unwrap().handle;
        assert_eq!(r.hub.pending().len(), 1);
        let gone = r.hub.stop(&r.rt, Some("game"), false).unwrap();
        assert_eq!(gone[0].handle, handle);
        assert!(r.hub.pending().is_empty());
    }

    #[tokio::test]
    async fn a_lifetime_past_the_clock_does_not_break_the_space() {
        let r = Rig::new().await;
        let forever = crate::convert::from_dur(&pbjson_types::Duration {
            seconds: i64::MAX,
            nanos: 0,
        });
        let sandboxes = r.rt.sandboxes();
        sandboxes.set_local_expiry("box", forever, None).unwrap();
        let (at, _) = sandboxes.local_expiry("box").expect("a lifetime");
        assert!(at > std::time::SystemTime::now());
    }

    #[tokio::test]
    async fn a_damaged_data_count_refuses_new_shares_and_is_kept() {
        let r = Rig::new().await;
        let path = r.dir.path().join("share/usage.json");
        std::fs::write(&path, "{ damaged").unwrap();
        let target = Target::SpacePort {
            space: KEY.into(),
            port: PORT,
        };
        let e = r.hub.check_tree_cap(&r.rt, &target).unwrap_err();
        assert!(e.to_string().contains("usage.json"), "{e}");
        r.hub.keepalive_tcp(&r.rt).await;
        assert_eq!(std::fs::read(&path).unwrap(), b"{ damaged");
    }
}
