//! Exits: where a Space's internet traffic leaves ("Exit through").
//!
//! A Space's network settings may name an exit ([`EgressVia`]): this
//! machine (what the hotspot gives a Space), another Space of its tree, or a
//! SOCKS5 proxy. The exit is the hotspot's machinery, kept running by this
//! process for every running Space whose settings name one:
//!
//! - **Closed by default.** With an exit, the Space's own direct internet is
//!   closed by its host ([`cua_vmm::network::compile`]). The only way out
//!   is the SOCKS5 listener on its loopback (`ALL_PROXY` and the other proxy
//!   variables point new processes at it), relayed to this process.
//! - **Rules first.** Every connection the exit makes for the Space passes
//!   the Space's own rules ([`ExitPolicy`], from
//!   [`NetworkSettings::exit_settings`]): platform denies, this computer's own
//!   addresses and the daemon, the user's lists and the preset (Internet only
//!   keeps the local network out). Only then is it dialed.
//! - **Fail closed.** When the exit goes away (this computer offline, the exit
//!   Space stopped, the proxy unreachable) connections fail: the Space has
//!   no internet, never an open path. Rules that can't be compiled refuse
//!   everything ([`ExitPolicy::deny_all`]).
//! - **Live.** A change to the Space's rules holds for the exit's next
//!   connection ([`LiveExitPolicy`]); the ones already open stay.
//! - **Inherited.** A child keeps its parent's exit and can't leave it
//!   ([`NetworkSettings::intersect`]).
//!
//! The hotspot (`hotspot_start`) is the same thing started by hand for one
//! run: "This computer" as the exit, until `hotspot_stop`. A hotspot started
//! by hand wins over a Space's saved exit until it stops. It reads the saved
//! rules for each connection ([`this_machine_saved`]), because the process
//! that serves it (the app, an MCP server) is often not the one that changes
//! them.

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, RwLock};

use cua_vmm::egress::{Domains, Net, Proto, Reason, Rule, Rules};
use cua_vmm::network::{EgressVia, Mode, NetworkContext, NetworkPreset, NetworkSettings};
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_tungstenite::tungstenite;

use crate::error::{Error, Result};
use crate::hotspot::{Dialer, ExitStream, HotspotOptions, boxed};
use crate::registry::SavedSeen;
use crate::space::Space;
use cua_spacesd_client::pb;

/// Where the topology hint goes in a guest, and where it goes when `/etc`
/// is not writable by the guest's daemon.
pub const TOPOLOGY_PATHS: [&str; 2] = ["/etc/cua/network.json", "/run/cua/network.json"];

/// What the exit checks before it dials: the Space's rules, as if it had
/// no exit, compiled for the computer that makes the connection (its own
/// addresses and the daemon closed), and its rules by name. The default
/// refuses everything.
#[derive(Clone, Debug)]
pub struct ExitPolicy {
    /// Refuse every connection, whatever `rules` and `domains` say (an
    /// empty [`Rules`] accepts everything).
    pub deny_all: bool,
    pub rules: Rules,
    pub domains: Domains,
}

impl Default for ExitPolicy {
    fn default() -> Self {
        ExitPolicy::deny_all()
    }
}

impl ExitPolicy {
    /// Refuses every connection: what an exit falls back to when it has no
    /// rules it can trust.
    pub fn deny_all() -> ExitPolicy {
        ExitPolicy {
            deny_all: true,
            rules: Rules::default(),
            domains: Domains::default(),
        }
    }

    /// The policy of a Space with `settings`.
    pub fn of(settings: &NetworkSettings) -> Result<ExitPolicy> {
        ExitPolicy::compile(settings, &exit_context())
    }

    fn compile(settings: &NetworkSettings, ctx: &NetworkContext) -> Result<ExitPolicy> {
        let (mut rules, domains) =
            cua_vmm::network::compile_named(&settings.exit_settings(), ctx, Mode::Secure)
                .map_err(|e| Error::invalid(e.0))?;
        if settings.preset != NetworkPreset::Unprotected {
            // With the other default denies: after the user's lists, before
            // the catch-all.
            let at = rules
                .rules
                .iter()
                .position(|r| r.reason == Reason::DefaultNone)
                .unwrap_or(rules.rules.len());
            let more = nets(&RESERVED_V6).map(|n| Rule::net(n, false, Reason::DefaultReserved));
            rules.rules.splice(at..at, more);
        }
        Ok(ExitPolicy {
            // Nothing can pass: a name is not even looked up, which would
            // carry it out of a Space without network.
            deny_all: settings.default_drops() && settings.custom.allow.is_empty(),
            rules,
            domains,
        })
    }

    /// Internet only (the hotspot's default).
    pub fn default_internet() -> ExitPolicy {
        ExitPolicy::of(&NetworkSettings::internet()).unwrap_or_else(|e| {
            tracing::error!(error = %e, "the default exit rules did not compile; refusing everything");
            ExitPolicy::deny_all()
        })
    }

    /// Why a connection to `host:port` is refused, or `None`: a name rule
    /// first, then every address it resolves to (all must pass, so a name
    /// that points one answer at a private address is refused). Returns the
    /// addresses to dial.
    ///
    /// An allowed name lifts the catch-all of a Space without internet and
    /// nothing else: whoever runs the name picks its addresses, so a private
    /// one needs a rule for that address (the network gateway does the same).
    pub async fn admit(&self, host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
        let refused = |why: String| std::io::Error::new(std::io::ErrorKind::PermissionDenied, why);
        // Before anything else: not even a lookup leaves this computer.
        if self.deny_all {
            return Err(refused(format!("{host}: this exit refuses everything")));
        }
        let named = host.parse::<IpAddr>().is_err();
        let mut name_allowed = false;
        if named {
            if self.domains.deny.iter().any(|p| name_matches(p, host)) {
                return Err(refused(format!("{host}: a name its rules block")));
            }
            name_allowed = self.domains.allow.iter().any(|p| name_matches(p, host));
            // The question itself would leave a Space that has no internet.
            if !name_allowed && self.defaults_to_none() {
                return Err(refused(format!("{host}: not a name its rules allow")));
            }
        }
        let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port)).await?.collect();
        if addrs.is_empty() {
            return Err(refused(format!("{host}: no address")));
        }
        let own = own_addresses();
        for a in &addrs {
            let ip = a.ip();
            if let Some(r) = self.decide(ip, port, &own)
                && !r.accept
                && !(name_allowed && r.reason == Reason::DefaultNone)
            {
                let hint = if name_allowed
                    && matches!(r.reason, Reason::DefaultLan | Reason::DefaultReserved)
                {
                    " (an allowed name opens public addresses only; allow the address too)"
                } else {
                    ""
                };
                return Err(refused(format!(
                    "{host} ({ip}:{port}): {}{hint}",
                    r.reason.as_str()
                )));
            }
        }
        Ok(addrs)
    }

    /// Whether what no rule names is refused.
    fn defaults_to_none(&self) -> bool {
        self.rules
            .rules
            .iter()
            .any(|r| r.reason == Reason::DefaultNone)
    }

    /// The rule that decides a TCP connection to `ip` on `port` from this
    /// computer, whose interfaces have the addresses `own` now. [`Rules`]
    /// leaves the rules for the enforcing host's own addresses to the host's
    /// firewall; the exit has none, so it judges them here.
    fn decide(&self, ip: IpAddr, port: u16, own: &[IpAddr]) -> Option<&Rule> {
        let ip = ip.to_canonical();
        self.rules.rules.iter().find(|r| {
            if !r.host_local {
                return r.matches(ip, Some(Proto::Tcp), Some(port));
            }
            r.proto.is_none_or(|p| p == Proto::Tcp)
                && r.ports.as_ref().is_none_or(|l| l.contains(&port))
                && (own.contains(&ip)
                    || nets(&THIS_COMPUTER).any(|n| n.contains(ip))
                        && (r.reason == Reason::PlatformDaemon || !self.opens_loopback(ip)))
        })
    }

    /// Whether the user's allow list opens `ip`, an address of this
    /// computer's loopback, by an entry for the loopback. `all` or another
    /// wide range means the internet.
    fn opens_loopback(&self, ip: IpAddr) -> bool {
        self.rules.rules.iter().any(|r| {
            r.reason == Reason::UserAllow
                && r.net.contains(ip)
                && nets(&LOOPBACK).any(|n| n.covers(&r.net))
        })
    }
}

/// The [`ExitPolicy`] a running exit enforces, shared with its dialer:
/// [`Self::store`] replaces it for every connection dialed from then on,
/// without restarting the exit.
#[derive(Clone, Debug)]
pub struct LiveExitPolicy(Arc<RwLock<Arc<ExitPolicy>>>);

impl From<Arc<ExitPolicy>> for LiveExitPolicy {
    fn from(policy: Arc<ExitPolicy>) -> Self {
        LiveExitPolicy(Arc::new(RwLock::new(policy)))
    }
}

impl LiveExitPolicy {
    /// The policy now.
    pub fn load(&self) -> Arc<ExitPolicy> {
        self.0.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Enforces `policy` from now on.
    pub fn store(&self, policy: ExitPolicy) {
        *self.0.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(policy);
    }

    /// [`ExitPolicy::admit`] under the policy in force when it answers: one
    /// replaced while a name was looked up is not the one that decides.
    pub async fn admit(&self, host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
        loop {
            let policy = self.load();
            let addrs = policy.admit(host, port).await?;
            if Arc::ptr_eq(&policy, &self.load()) {
                return Ok(addrs);
            }
        }
    }
}

/// This computer's loopback.
const LOOPBACK: [&str; 2] = ["127.0.0.0/8", "::1/128"];

/// Addresses that connect to this computer itself: its loopback, and the
/// unspecified addresses, which the system takes for it.
const THIS_COMPUTER: [&str; 4] = ["127.0.0.0/8", "0.0.0.0/8", "::1/128", "::/128"];

/// IPv6 ranges that are not the public internet and that the default denies
/// of [`cua_vmm::network`] leave out: forms that carry an IPv4 address
/// (compatible, local NAT64, Teredo, 6to4) and site-local.
const RESERVED_V6: [&str; 5] = [
    "::/96",
    "64:ff9b:1::/48",
    "2001::/32",
    "2002::/16",
    "fec0::/10",
];

fn nets(list: &'static [&'static str]) -> impl Iterator<Item = Net> {
    list.iter()
        .map(|s| Net::parse(s).expect("a valid built-in network"))
}

/// The addresses of this computer's interfaces now, loopback left out.
fn own_addresses() -> Vec<IpAddr> {
    if cfg!(unix) {
        return cua_vmm::network::host_addresses();
    }
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|i| !i.is_loopback())
        .map(|i| i.ip())
        .collect()
}

/// What the computer making the exit's connections knows: its own addresses
/// and the daemon's ports, closed.
pub fn exit_context() -> NetworkContext {
    NetworkContext {
        host_addrs: own_addresses(),
        daemon_ports: cua_vmm::network::daemon_ports(),
        ..Default::default()
    }
}

/// `pattern` (`example.com` or `*.example.com`) matches `name`.
fn name_matches(pattern: &str, name: &str) -> bool {
    let p = pattern.trim().trim_end_matches('.').to_ascii_lowercase();
    let n = name.trim().trim_end_matches('.').to_ascii_lowercase();
    match p.strip_prefix("*.") {
        Some(rest) => n.ends_with(&format!(".{rest}")),
        None => n == p,
    }
}

/// Dials from this computer, rules first.
pub fn this_machine(policy: impl Into<LiveExitPolicy>) -> Dialer {
    let policy = policy.into();
    Arc::new(move |host: String, port: u16| {
        let policy = policy.clone();
        Box::pin(async move {
            let addrs = policy.admit(&host, port).await?;
            // The checked addresses, not a second lookup: a name can't
            // answer differently between the check and the dial.
            let s = tokio::net::TcpStream::connect(&addrs[..]).await?;
            Ok(boxed(s))
        })
    })
}

/// Dials from this computer under the network rules saved for Space `key`,
/// read for each connection: a change holds for the next one, whichever
/// process made it. Rules that can't be read or compiled refuse it, and so
/// do rules, or a Space, that `seen` had and are gone.
pub(crate) fn this_machine_saved(
    spaces: crate::Spaces,
    key: String,
    seen: Arc<Mutex<SavedSeen>>,
) -> Dialer {
    Arc::new(move |host: String, port: u16| {
        let (spaces, key, seen) = (spaces.clone(), key.clone(), seen.clone());
        Box::pin(async move {
            let addrs = spaces.admit_saved(&key, &seen, &host, port).await?;
            let s = tokio::net::TcpStream::connect(&addrs[..]).await?;
            Ok(boxed(s))
        })
    })
}

/// Dials through the SOCKS5 proxy at `url`, rules first. The proxy is given
/// the checked addresses, never the name, so it has nothing to resolve.
pub fn socks5(policy: impl Into<LiveExitPolicy>, url: String) -> Result<Dialer> {
    let policy = policy.into();
    let target = cua_vmm::network::socks5_target(&url).map_err(|e| Error::invalid(e.0))?;
    let target = Arc::new(target);
    Ok(Arc::new(move |host: String, port: u16| {
        let (policy, target) = (policy.clone(), target.clone());
        Box::pin(async move {
            let addrs = policy.admit(&host, port).await?;
            let s = socks5_dial(
                &addrs,
                target.user.as_deref(),
                target.pass.as_deref(),
                || tokio::net::TcpStream::connect((target.host.as_str(), target.port)),
            )
            .await?;
            Ok(boxed(s))
        })
    }))
}

/// Dials through the exit of Space `exit` (its `StartExit` listener,
/// reached over its tunnel), rules first. The exit is given the checked
/// addresses, never the name. The exit Space's own rules apply there too:
/// its host enforces them on what it dials.
pub fn through_space(
    spaces: crate::Spaces,
    exit: String,
    policy: impl Into<LiveExitPolicy>,
) -> Dialer {
    let policy = policy.into();
    let port: Arc<tokio::sync::Mutex<Option<u16>>> = Arc::default();
    Arc::new(move |host: String, dport: u16| {
        let (spaces, exit, policy, port) =
            (spaces.clone(), exit.clone(), policy.clone(), port.clone());
        Box::pin(async move {
            let addrs = policy.admit(&host, dport).await?;
            let io = |e: Error| std::io::Error::other(e.to_string());
            let space = spaces.space(&exit).await.map_err(io)?;
            for attempt in 0..2 {
                let p = {
                    let mut cached = port.lock().await;
                    match *cached {
                        Some(p) if attempt == 0 => p,
                        _ => {
                            let p = space.start_exit().await.map_err(io)?;
                            *cached = Some(p);
                            p
                        }
                    }
                };
                let open = || async { space.open_loopback(p).await.map_err(io) };
                match socks5_dial(&addrs, None, None, open).await {
                    Ok(s) => return Ok(s),
                    // The exit's daemon restarted (a new listener): ask
                    // again once.
                    Err(_) if attempt == 0 => continue,
                    Err(e) => return Err(e),
                }
            }
            Err(std::io::Error::other("the exit Space did not answer"))
        })
    })
}

/// The first of the checked `addrs` the SOCKS5 server behind `open` connects
/// to, each asked on a connection of its own. A server that can't be reached
/// or refuses the login is not asked again for the other addresses.
async fn socks5_dial<S, F, Fut>(
    addrs: &[SocketAddr],
    user: Option<&str>,
    pass: Option<&str>,
    open: F,
) -> std::io::Result<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: Fn() -> Fut,
    Fut: Future<Output = std::io::Result<S>>,
{
    let mut last = std::io::Error::other("socks5: no address to connect to");
    for addr in addrs {
        let mut s = open().await?;
        socks5_login(&mut s, user, pass).await?;
        match socks5_request(&mut s, *addr).await {
            Ok(()) => return Ok(s),
            Err(e) => last = e,
        }
    }
    Err(last)
}

fn socks5_error(why: &str) -> std::io::Error {
    std::io::Error::other(format!("socks5: {why}"))
}

/// The SOCKS5 greeting over `s`: no authentication, or username and password.
async fn socks5_login<S: AsyncRead + AsyncWrite + Unpin>(
    s: &mut S,
    user: Option<&str>,
    pass: Option<&str>,
) -> std::io::Result<()> {
    let bad = socks5_error;
    let creds = user.is_some();
    if creds {
        s.write_all(&[5, 2, 0, 2]).await?;
    } else {
        s.write_all(&[5, 1, 0]).await?;
    }
    let mut hello = [0u8; 2];
    s.read_exact(&mut hello).await?;
    if hello[0] != 5 {
        return Err(bad("not a SOCKS5 proxy"));
    }
    match hello[1] {
        0 => {}
        2 if creds => {
            let (u, p) = (user.unwrap_or_default(), pass.unwrap_or_default());
            if u.len() > 255 || p.len() > 255 {
                return Err(bad("username or password too long"));
            }
            let mut auth = vec![1, u.len() as u8];
            auth.extend_from_slice(u.as_bytes());
            auth.push(p.len() as u8);
            auth.extend_from_slice(p.as_bytes());
            s.write_all(&auth).await?;
            let mut ok = [0u8; 2];
            s.read_exact(&mut ok).await?;
            if ok[1] != 0 {
                return Err(bad("the proxy refused the username and password"));
            }
        }
        _ => {
            return Err(bad(
                "the proxy wants an authentication this exit doesn't offer",
            ));
        }
    }
    Ok(())
}

/// A SOCKS5 `CONNECT` to `addr` over `s`, after [`socks5_login`]. It takes an
/// address and not a name: what connects is what the rules checked.
async fn socks5_request<S: AsyncRead + AsyncWrite + Unpin>(
    s: &mut S,
    addr: SocketAddr,
) -> std::io::Result<()> {
    let bad = socks5_error;
    let mut req = vec![5, 1, 0];
    // An IPv4-mapped IPv6 address is checked as its IPv4 address.
    match addr.ip().to_canonical() {
        IpAddr::V4(ip) => {
            req.push(1);
            req.extend_from_slice(&ip.octets());
        }
        IpAddr::V6(ip) => {
            req.push(4);
            req.extend_from_slice(&ip.octets());
        }
    }
    req.extend_from_slice(&addr.port().to_be_bytes());
    s.write_all(&req).await?;
    let mut head = [0u8; 4];
    s.read_exact(&mut head).await?;
    if head[1] != 0 {
        return Err(bad(&format!(
            "the proxy refused the connection (code {})",
            head[1]
        )));
    }
    let skip = match head[3] {
        1 => 4,
        4 => 16,
        3 => {
            let mut len = [0u8; 1];
            s.read_exact(&mut len).await?;
            usize::from(len[0])
        }
        _ => return Err(bad("an answer this exit can't read")),
    };
    let mut rest = vec![0u8; skip + 2];
    s.read_exact(&mut rest).await?;
    Ok(())
}

impl Space {
    /// `TunnelService.StartExit`: this Space as an exit of its tree; the
    /// port of its SOCKS5 listener on its loopback.
    pub async fn start_exit(&self) -> Result<u16> {
        self.require("exit")?;
        let resp = self
            .spacesd()?
            .tunnel()
            .start_exit(pb::StartExitRequest { socks_port: 0 })
            .await
            .map_err(cua_spacesd_client::Error::from)?
            .into_inner();
        resp.socks_address
            .parse::<SocketAddr>()
            .map(|a| a.port())
            .map_err(|_| Error::Stream(format!("exit address {:?}", resp.socks_address)))
    }

    /// `TunnelService.StopExit`.
    pub async fn stop_exit(&self) -> Result<()> {
        self.spacesd()?
            .tunnel()
            .stop_exit(pb::StopExitRequest {})
            .await
            .map_err(cua_spacesd_client::Error::from)?;
        Ok(())
    }

    /// A TCP connection to `port` on this Space's loopback, over its tunnel
    /// (`TunnelService.Forward`).
    pub async fn open_loopback(&self, port: u16) -> Result<ExitStream> {
        let resp = self
            .spacesd()?
            .tunnel()
            .forward(pb::ForwardRequest {
                port: u32::from(port),
                host: "127.0.0.1".into(),
                ttl: None,
            })
            .await
            .map_err(cua_spacesd_client::Error::from)?
            .into_inner();
        let ws = self.open_websocket("tunnel", &resp.ws_path, None).await?;
        Ok(Box::new(ws_stream(ws)))
    }
}

/// A WebSocket of binary frames as a byte stream.
fn ws_stream<S>(ws: tokio_tungstenite::WebSocketStream<S>) -> tokio::io::DuplexStream
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (ours, theirs) = tokio::io::duplex(256 * 1024);
    let (mut sink, mut source) = ws.split();
    let (mut rd, mut wr) = tokio::io::split(theirs);
    tokio::spawn(async move {
        let up = async {
            let mut buf = vec![0u8; 32 * 1024];
            loop {
                let n = match rd.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                if sink
                    .send(tungstenite::Message::Binary(buf[..n].to_vec().into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            let _ = sink.close().await;
        };
        let down = async {
            while let Some(Ok(m)) = source.next().await {
                match m {
                    tungstenite::Message::Binary(b) => {
                        if wr.write_all(&b).await.is_err() {
                            break;
                        }
                    }
                    tungstenite::Message::Close(_) => break,
                    _ => {}
                }
            }
            let _ = wr.shutdown().await;
        };
        tokio::join!(up, down);
    });
    ours
}

/// The exit a running Space has now.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ExitStatus {
    /// Space id.
    pub space: String,
    /// `this-computer`, `space:<id>` or the proxy (credentials left out).
    pub via: String,
    /// One plain line ("This computer").
    pub label: String,
    /// `active`, `waiting_for_peer`, `starting` or `unreachable`.
    pub state: String,
    /// Why it isn't active, in plain words.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// The `(address, name)` of every other member of the tree in a topology
/// hint that has a tree address, for the guest's hosts file.
pub fn hosts_entries(topology: &serde_json::Value) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = topology["tree"]["members"]
        .as_array()
        .map(|a| a.as_slice())
        .unwrap_or_default()
        .iter()
        .filter(|m| m["relation"] != "self")
        .filter_map(|m| {
            let addr = m["address"].as_str()?;
            let name = m["name"].as_str()?;
            addr.parse::<std::net::Ipv4Addr>().ok()?;
            // Only DNS labels and dots reach a shell line.
            name.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
                .then(|| (addr.to_string(), name.to_string()))
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// The shell script that makes the hosts file of a guest list `entries`
/// between two marker lines (replacing an earlier block; without entries,
/// removing it). The file is rewritten in place, so a bind-mounted
/// `/etc/hosts` stays one.
pub fn hosts_script(entries: &[(String, String)]) -> String {
    let mut s = String::from(
        "f=/etc/hosts; t=$(mktemp) || exit 1; \
         sed '/^# cua-tree begin$/,/^# cua-tree end$/d' \"$f\" > \"$t\" || exit 1; ",
    );
    if !entries.is_empty() {
        s.push_str("{ printf '%s\\n' '# cua-tree begin'; ");
        for (addr, name) in entries {
            s.push_str(&format!("printf '%s %s\\n' '{addr}' '{name}'; "));
        }
        s.push_str("printf '%s\\n' '# cua-tree end'; } >> \"$t\"; ");
    }
    s.push_str("cat \"$t\" > \"$f\"; rm -f \"$t\"");
    s
}

/// A running exit, as this process keeps it.
#[derive(Clone, Debug)]
pub(crate) struct ExitRun {
    via: EgressVia,
    /// The destinations its guest keeps off the exit, as started.
    bypass: Vec<String>,
    /// The settings `policy` was compiled from.
    exit_settings: NetworkSettings,
    /// What its dialer enforces.
    policy: LiveExitPolicy,
    /// The [`crate::hotspot::Hotspot::owner`] of the hotspot that uses
    /// `policy`; `None` when none could be started.
    hotspot_owner: Option<u64>,
    note: Option<String>,
}

impl ExitRun {
    /// What brings this exit in line with the saved settings.
    fn step(
        &self,
        via: &EgressVia,
        bypass: &[String],
        exit_settings: &NetworkSettings,
        alive: bool,
    ) -> ExitStep {
        if !alive || self.via != *via || self.bypass != bypass {
            ExitStep::Restart
        } else if self.exit_settings != *exit_settings || self.policy.load().deny_all {
            // Rules that did not compile are tried again.
            ExitStep::Swap
        } else {
            ExitStep::Keep
        }
    }
}

/// See [`ExitRun::step`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExitStep {
    /// Nothing changed.
    Keep,
    /// Only the rules changed: replace them under the running exit.
    Swap,
    /// The guest's half or the way out changed, or the exit is down.
    Restart,
}

/// The exits this process keeps (`Spaces::exits`).
#[derive(Debug, Default)]
pub(crate) struct ExitTable {
    runs: tokio::sync::Mutex<BTreeMap<String, ExitRun>>,
    /// One reconcile at a time per Space. Taken before (never while
    /// holding) `runs` or the hotspot table.
    turns: crate::turns::Turns,
}

impl ExitTable {
    /// Waits for `key`'s turn, held until the guard drops.
    pub(crate) async fn turn(&self, key: &str) -> tokio::sync::OwnedMutexGuard<()> {
        self.turns.wait(key).await
    }
}

/// The policy of an exit with `settings`, and what to tell the user when
/// they don't compile: it then refuses everything.
fn policy_or_deny(settings: &NetworkSettings) -> (ExitPolicy, Option<String>) {
    match ExitPolicy::of(settings) {
        Ok(p) => (p, None),
        Err(e) => (
            ExitPolicy::deny_all(),
            Some(format!(
                "This Space's network rules can't be applied ({e}); it has no internet until \
                 they are fixed."
            )),
        ),
    }
}

/// The destinations that keep the Space's own network next to an exit: its
/// tree, its loopback and this computer's name for the host.
pub fn exit_bypass(tree_suffix: Option<&str>) -> Vec<String> {
    let mut v: Vec<String> = vec![
        cua_vmm::tree::RANGE.into(),
        "127.0.0.0/8".into(),
        "localhost".into(),
        crate::topology::HOST_NAME.into(),
    ];
    if let Some(t) = tree_suffix {
        v.push(t.to_string());
    }
    v
}

/// What a Space's saved exit says in plain words, credentials left out.
fn via_word_public(v: &EgressVia) -> String {
    match v {
        EgressVia::Socks5(url) => match cua_vmm::network::socks5_target(url) {
            Ok(t) => format!(
                "{}://{}:{}",
                url.split("://").next().unwrap_or("socks5"),
                t.host,
                t.port
            ),
            Err(_) => "socks5".into(),
        },
        other => other.as_word(),
    }
}

impl crate::Spaces {
    /// The network settings saved for Space `key`, or why there are none to
    /// trust ([`crate::registry::Registry::saved_network`]). Off the async
    /// threads: the registry may be waiting for another process.
    pub(crate) async fn saved_network(
        &self,
        key: &str,
        seen: &Arc<Mutex<SavedSeen>>,
    ) -> Result<NetworkSettings> {
        let (spaces, key, seen) = (self.clone(), key.to_string(), seen.clone());
        tokio::task::spawn_blocking(move || spaces.inner.registry.saved_network(&key, &seen))
            .await
            .map_err(|e| Error::Io(std::io::Error::other(e)))?
    }

    /// [`ExitPolicy::admit`] under the rules saved for Space `key` when it
    /// answers, as [`LiveExitPolicy::admit`] does.
    async fn admit_saved(
        &self,
        key: &str,
        seen: &Arc<Mutex<SavedSeen>>,
        host: &str,
        port: u16,
    ) -> std::io::Result<Vec<SocketAddr>> {
        let refused = |e: Error| {
            std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("{host}: this Space's network rules can't be applied ({e})"),
            )
        };
        let mut settings = self.saved_network(key, seen).await.map_err(refused)?;
        loop {
            let policy = ExitPolicy::of(&settings).map_err(refused)?;
            let addrs = policy.admit(host, port).await?;
            let now = self.saved_network(key, seen).await.map_err(refused)?;
            if now == settings {
                return Ok(addrs);
            }
            settings = now;
        }
    }

    /// A Space's exit changed (or might have): start, change or stop it in
    /// the background.
    pub(crate) fn exit_changed(&self, key: &str) {
        let (spaces, key) = (self.clone(), key.to_string());
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                if let Err(e) = spaces.reconcile_exit(&key).await {
                    tracing::warn!(space = %key, error = %e, "exit");
                }
                if let Err(e) = spaces.reconcile_host_ports(&key).await {
                    tracing::warn!(space = %key, error = %e, "host ports");
                }
            });
        }
    }

    /// Brings every Space's exit and published host ports in line with its
    /// saved settings. The daemon calls it periodically (and a Space that
    /// starts, or whose guest daemon restarted, is caught up here).
    pub async fn reconcile_network(&self) {
        self.reconcile_exits().await;
        // Members on other computers first: the hub and the topology below
        // include them.
        self.reconcile_overlay().await;
        self.reconcile_tree_hub().await;
        self.write_topologies().await;
        let mut keys: Vec<String> = self
            .inner
            .registry
            .all_meta()
            .into_iter()
            .filter(|(k, m)| {
                k.starts_with("local:")
                    && m.network
                        .as_ref()
                        .is_some_and(|n| !crate::host_ports::published_ports(n).is_empty())
            })
            .map(|(k, _)| k)
            .collect();
        // Containers that get the tree proxy.
        let linked = self.linked_trees();
        for (k, m) in self.inner.registry.all_meta() {
            if !k.starts_with("local:") || keys.contains(&k) {
                continue;
            }
            let tree = self.book_tree_of(&k);
            let running = cua_vmm::tree::running_members(&tree);
            let settings = crate::network::settings_of(Some(&m));
            if self.is_running(&k)
                && crate::tree_proxy::wanted(&settings, &running, linked.contains(&tree))
            {
                keys.push(k);
            }
        }
        keys.extend(self.inner.host_ports.keys());
        keys.sort();
        keys.dedup();
        for key in keys {
            if let Err(e) = self.reconcile_host_ports(&key).await {
                tracing::debug!(space = %key, error = %e, "host ports");
            }
        }
    }

    /// Brings every exit in line with the saved settings: running Spaces
    /// with an exit get one, the others lose theirs. The daemon calls it
    /// periodically; changes call [`Self::exit_changed`] at once.
    pub async fn reconcile_exits(&self) {
        let mut keys: Vec<String> = self
            .inner
            .registry
            .all_meta()
            .into_iter()
            .filter(|(k, m)| {
                k.starts_with("local:") && m.network.as_ref().is_some_and(|n| n.via.is_some())
            })
            .map(|(k, _)| k)
            .collect();
        keys.extend(self.inner.exits.runs.lock().await.keys().cloned());
        keys.sort();
        keys.dedup();
        for key in keys {
            if let Err(e) = self.reconcile_exit(&key).await {
                tracing::debug!(space = %key, error = %e, "exit");
            }
        }
    }

    /// [`Self::reconcile_exits`] for one Space. Calls for the same Space
    /// take turns, each reading the saved settings afresh, so the last
    /// change always wins.
    pub async fn reconcile_exit(&self, key: &str) -> Result<()> {
        let turn = self.inner.exits.turn(key).await;
        let settings = self
            .inner
            .registry
            .meta(key)
            .and_then(|m| m.network.clone());
        let via = settings.as_ref().and_then(|s| s.via.clone());
        let running = self.is_running(key);
        let current = self.inner.exits.runs.lock().await.get(key).cloned();
        // The hotspot in the Space's slot: whose it is, and if it is served.
        let slot = {
            let hotspots = self.inner.hotspots.lock().await;
            hotspots.get(key).map(|h| (h.owner(), h.is_running()))
        };
        let alive = match slot {
            Some((owner, alive)) => {
                if current.as_ref().and_then(|c| c.hotspot_owner) != Some(owner) {
                    // A hotspot someone started by hand wins until it stops.
                    // It has its own rules: an exit it replaced is over.
                    self.retire_exit(key).await;
                    return Ok(());
                }
                alive
            }
            None => false,
        };
        let (Some(via), true) = (via, running) else {
            // Closed first, whatever becomes of stopping it.
            if self.retire_exit(key).await {
                let _ = self.hotspot_stop(Some(key)).await;
                tracing::info!(space = %key, "exit stopped");
            }
            return Ok(());
        };
        let exit_settings = settings.unwrap_or_default().exit_settings();
        let bypass = exit_bypass(self.tree_suffix(key).as_deref());
        let step = current.as_ref().map_or(ExitStep::Restart, |c| {
            c.step(&via, &bypass, &exit_settings, alive)
        });
        match (step, current) {
            (ExitStep::Keep, _) => {}
            (ExitStep::Swap, Some(run)) => {
                let (policy, note) = policy_or_deny(&exit_settings);
                run.policy.store(policy);
                if note != run.note {
                    match &note {
                        Some(note) => tracing::warn!(space = %key, note = %note, "exit rules"),
                        None => tracing::info!(space = %key, "exit rules apply again"),
                    }
                }
                self.inner.exits.runs.lock().await.insert(
                    key.to_string(),
                    ExitRun {
                        exit_settings,
                        note,
                        ..run
                    },
                );
                tracing::debug!(space = %key, "exit rules updated");
            }
            _ => {
                self.restart_exit(key, via, bypass, exit_settings).await?;
            }
        }
        // The hint may take a while to write; a rule change must not wait.
        drop(turn);
        self.write_topology(key).await;
        Ok(())
    }

    /// Closes the exit this process keeps for `key` and forgets it; whether
    /// there was one. Its hotspot, if it still has one, is the caller's to
    /// stop. Call it in `key`'s turn, without the hotspot table.
    pub(crate) async fn retire_exit(&self, key: &str) -> bool {
        let run = self.inner.exits.runs.lock().await.remove(key);
        if let Some(run) = &run {
            run.policy.store(ExitPolicy::deny_all());
        }
        run.is_some()
    }

    /// Starts Space `key`'s exit, ending the one it has first. Call it in
    /// `key`'s turn.
    async fn restart_exit(
        &self,
        key: &str,
        via: EgressVia,
        bypass: Vec<String>,
        exit_settings: NetworkSettings,
    ) -> Result<()> {
        // Ended before anything below can fail, so an exit that can't be
        // replaced is closed rather than left on its old rules.
        if self.retire_exit(key).await {
            let _ = self.hotspot_stop(Some(key)).await;
        }
        let (policy, rules_note) = policy_or_deny(&exit_settings);
        let policy = LiveExitPolicy::from(Arc::new(policy));
        let dialer = match &via {
            EgressVia::ThisMachine => this_machine(policy.clone()),
            EgressVia::Socks5(url) => socks5(policy.clone(), url.clone())?,
            EgressVia::Space(id) => through_space(self.clone(), id.clone(), policy.clone()),
        };
        let space = self.space(key).await?;
        let opts = HotspotOptions {
            socks_port: 0,
            set_system_proxy: true,
            bypass: bypass.clone(),
            dialer: Some(dialer),
        };
        let (hotspot_owner, note) = if !space.supports("hotspot") {
            // Fail closed: its direct internet stays shut, and nothing
            // carries it out. Say so.
            let note = format!(
                "This Space can't use {}: its image has no Cua exit support, so it has no \
                 internet. Use an image with cua-spacesd, or remove the exit.",
                via.label()
            );
            (None, Some(note))
        } else {
            match self.hotspot_start_owned(key, opts).await {
                Ok((_, owner)) => (Some(owner), rules_note),
                Err(e) => {
                    let note = format!(
                        "{} can't carry this Space's traffic right now ({e}); it has no internet \
                         until it can.",
                        via.label()
                    );
                    (None, Some(note))
                }
            }
        };
        tracing::info!(space = %key, via = %via_word_public(&via), "exit started");
        self.inner.exits.runs.lock().await.insert(
            key.to_string(),
            ExitRun {
                via,
                bypass,
                exit_settings,
                policy,
                hotspot_owner,
                note,
            },
        );
        Ok(())
    }

    /// The exits of the running Spaces (the indicator on this computer).
    pub async fn exits(&self) -> Vec<ExitStatus> {
        let runs: Vec<(String, ExitRun)> = self
            .inner
            .exits
            .runs
            .lock()
            .await
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let mut out = Vec::new();
        for (space, run) in runs {
            let state = match &run.note {
                Some(_) => "unreachable".to_string(),
                None => match self.hotspot_statuses(Some(&space)).await {
                    Ok(s) => s
                        .first()
                        .map(|s| s.state.clone())
                        .unwrap_or_else(|| "starting".into()),
                    Err(_) => "starting".into(),
                },
            };
            out.push(ExitStatus {
                via: via_word_public(&run.via),
                label: run.via.label(),
                state,
                note: run.note.clone(),
                space,
            });
        }
        out
    }

    /// Writes the topology hint into Space `key` when it changed, and, for
    /// a Linux VM, the names of its tree's members into its `/etc/hosts`.
    async fn write_topology(&self, key: &str) {
        let Ok(value) = self.topology(key).await else {
            return;
        };
        let text = serde_json::to_string_pretty(&value).unwrap_or_default();
        let entries = hosts_entries(&value);
        let hash = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            text.hash(&mut h);
            entries.hash(&mut h);
            h.finish()
        };
        if self.inner.topologies.lock().await.get(key) == Some(&hash) {
            return;
        }
        let Ok(space) = self.space(key).await else {
            return;
        };
        let mut written = false;
        for path in TOPOLOGY_PATHS {
            if space.write(path, text.clone().into_bytes()).await.is_ok() {
                written = true;
                break;
            }
        }
        // Linux VMs have no gateway resolver answering tree names (macOS
        // and Windows VMs do, containers use their tree's network): the
        // names go into the guest's own hosts file.
        if written && self.is_linux_vm(key, &space).await {
            let script = hosts_script(&entries);
            match space
                .bash(&script, std::time::Duration::from_secs(20))
                .await
            {
                Ok(out) if out.success() => {}
                Ok(out) => {
                    tracing::debug!(space = %key, out = %out.render(), "tree names in /etc/hosts")
                }
                Err(e) => tracing::debug!(space = %key, error = %e, "tree names in /etc/hosts"),
            }
        }
        if written {
            self.inner
                .topologies
                .lock()
                .await
                .insert(key.to_string(), hash);
        }
    }

    /// Writes the topology hint into every running Space on this computer
    /// whose hint changed (a member came or went, its settings changed).
    async fn write_topologies(&self) {
        let keys: Vec<String> = self
            .inner
            .registry
            .all_meta()
            .into_keys()
            .filter(|k| k.starts_with("local:") && self.is_running(k))
            .collect();
        self.inner
            .topologies
            .lock()
            .await
            .retain(|k, _| keys.contains(k));
        for key in keys {
            self.write_topology(&key).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_ports::tests::{Guest, open, send, within};
    use cua_hotspot::Frame;

    #[test]
    fn names_match_exactly_or_by_suffix() {
        assert!(name_matches("pypi.org", "PyPI.org."));
        assert!(name_matches("*.github.com", "api.github.com"));
        assert!(!name_matches("*.github.com", "github.com"));
        assert!(!name_matches("pypi.org", "evilpypi.org"));
    }

    #[tokio::test]
    async fn the_exit_applies_the_spaces_rules_before_it_dials() {
        let p = ExitPolicy::default_internet();
        // Literal addresses resolve to themselves: no network needed.
        assert!(p.admit("1.1.1.1", 443).await.is_ok());
        for blocked in ["127.0.0.1", "169.254.169.254", "192.168.1.20", "10.0.0.5"] {
            let e = p.admit(blocked, 80).await.unwrap_err();
            assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{blocked}");
        }
        // A Space that allows its local network gets it at the exit too.
        let lan = ExitPolicy::of(&NetworkSettings::preset(
            cua_vmm::network::NetworkPreset::Lan,
        ))
        .unwrap();
        assert!(lan.admit("192.168.1.20", 80).await.is_ok());
        assert!(
            lan.admit("169.254.169.254", 80).await.is_err(),
            "metadata never"
        );
    }

    /// `settings` with `names` allowed. Unlike a saved rule, one here may be
    /// a name the system resolves by itself (`localhost`, `10.1`).
    fn allowing(settings: &NetworkSettings, names: &[&str]) -> ExitPolicy {
        let mut p = ExitPolicy::of(settings).unwrap();
        p.deny_all = false;
        p.domains.allow = names.iter().map(|n| n.to_string()).collect();
        p
    }

    fn custom(base: NetworkPreset, allow: &[&str], deny: &[&str]) -> NetworkSettings {
        NetworkSettings {
            preset: NetworkPreset::Custom,
            custom_base: base,
            custom: cua_vmm::egress::EgressPolicy {
                allow: allow.iter().map(|s| s.to_string()).collect(),
                deny: deny.iter().map(|s| s.to_string()).collect(),
            },
            ..Default::default()
        }
    }

    /// Whoever runs an allowed name points it where they like.
    #[tokio::test]
    async fn an_allowed_name_never_opens_a_private_address() {
        // Short forms of addresses: names to the exit, and resolved without
        // a network.
        let private = [
            "localhost",
            "127.1",
            "0",
            "10.1",
            "172.16.1",
            "192.168.1",
            "169.254.1",
            "169.254.43518", // the metadata address
            "1681915905",    // carrier-grade NAT
        ];
        for base in [NetworkPreset::Internet, NetworkPreset::None] {
            let p = allowing(&custom(base, &[], &[]), &private);
            for host in private {
                let e = p.admit(host, 80).await.unwrap_err();
                assert_eq!(
                    e.kind(),
                    std::io::ErrorKind::PermissionDenied,
                    "{base} {host}: {e}"
                );
            }
        }
        // It opens a public one, which is what it is for.
        let p = allowing(&custom(NetworkPreset::None, &[], &[]), &["1.1"]);
        assert!(p.admit("1.1", 443).await.is_ok());
        // The user's rule for the address opens it, and a deny closes it.
        let p = allowing(
            &custom(NetworkPreset::None, &["10.0.0.0/8"], &[]),
            &["10.1"],
        );
        assert!(p.admit("10.1", 80).await.is_ok());
        let p = allowing(&custom(NetworkPreset::None, &[], &["1.0.0.1"]), &["1.1"]);
        assert!(p.admit("1.1", 443).await.is_err());
    }

    #[tokio::test]
    async fn no_address_form_reaches_this_computer_or_a_private_network() {
        let p = ExitPolicy::default_internet();
        let v4 = |a, b, c, d| std::net::Ipv4Addr::new(a, b, c, d);
        let mut blocked: Vec<IpAddr> = vec![v4(100, 64, 0, 1).into(), v4(0, 0, 0, 0).into()];
        for ip in [v4(127, 0, 0, 1), v4(10, 0, 0, 1), v4(169, 254, 169, 254)] {
            let o = ip.octets();
            let [hi, lo] = [[o[0], o[1]], [o[2], o[3]]].map(u16::from_be_bytes);
            blocked.extend(
                [
                    ip.to_ipv6_mapped(),
                    std::net::Ipv6Addr::new(0, 0, 0, 0, 0, 0, hi, lo),
                    std::net::Ipv6Addr::new(0x64, 0xff9b, 0, 0, 0, 0, hi, lo),
                    std::net::Ipv6Addr::new(0x64, 0xff9b, 1, 0, 0, 0, hi, lo),
                    std::net::Ipv6Addr::new(0x2002, hi, lo, 0, 0, 0, 0, 1),
                ]
                .map(IpAddr::from),
            );
        }
        for ip in ["::", "::1", "fe80::1", "fec0::1", "fd12:3456::1"] {
            blocked.push(ip.parse().unwrap());
        }
        for ip in blocked {
            assert!(p.admit(&ip.to_string(), 80).await.is_err(), "{ip}");
        }
        assert!(p.admit("2606:4700:4700::1111", 443).await.is_ok());
    }

    #[tokio::test]
    async fn only_a_rule_for_the_loopback_opens_it() {
        let wide = ExitPolicy::of(&custom(NetworkPreset::Internet, &["all"], &[])).unwrap();
        for ip in ["127.0.0.1", "::1", "::", "0.0.0.0"] {
            assert!(wide.admit(ip, 80).await.is_err(), "{ip}");
        }
        assert!(wide.admit("192.168.1.20", 80).await.is_ok());
        let own = ExitPolicy::of(&with_loopback()).unwrap();
        assert!(own.admit("127.0.0.1", 80).await.is_ok());
    }

    #[test]
    fn the_daemon_and_this_computers_addresses_stay_closed() {
        let ctx = NetworkContext {
            daemon_ports: vec![3200],
            ..Default::default()
        };
        let accepts = |s: &NetworkSettings, ip: &str, port: u16, own: &[IpAddr]| {
            let p = ExitPolicy::compile(s, &ctx).unwrap();
            p.decide(ip.parse().unwrap(), port, own)
                .is_none_or(|r| r.accept)
        };
        // The user's own loopback rule, and no protection, leave it out.
        let open = NetworkSettings::preset(NetworkPreset::Unprotected);
        for s in [with_loopback(), open] {
            assert!(!accepts(&s, "127.0.0.1", 3200, &[]), "{s:?}");
            assert!(accepts(&s, "127.0.0.1", 3201, &[]), "{s:?}");
        }
        // An address this computer got after the rules were compiled.
        let internet = NetworkSettings::internet();
        let new: IpAddr = "2606:4700:4700::1111".parse().unwrap();
        assert!(accepts(&internet, &new.to_string(), 80, &[]));
        assert!(!accepts(&internet, &new.to_string(), 80, &[new]));
    }

    #[tokio::test]
    async fn a_space_without_internet_asks_only_for_the_names_it_allows() {
        let mut s = custom(NetworkPreset::None, &["pypi.org", "1.1.1.1"], &[]);
        let p = ExitPolicy::of(&s).unwrap();
        // `.invalid` never resolves: a lookup fails with another error.
        let e = p.admit("carried-out.invalid", 443).await.unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
        assert!(p.admit("1.1.1.1", 443).await.is_ok(), "no question asked");
        s.custom_base = NetworkPreset::Internet;
        let p = ExitPolicy::of(&s).unwrap();
        let e = p.admit("carried-out.invalid", 443).await.unwrap_err();
        assert_ne!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
    }

    #[tokio::test]
    async fn a_policy_that_denies_all_refuses_before_any_lookup() {
        for p in [ExitPolicy::default(), ExitPolicy::deny_all()] {
            assert!(p.deny_all);
            // `.invalid` never resolves: a lookup would fail with another
            // kind of error.
            for host in ["nowhere.invalid", "1.1.1.1", "127.0.0.1", "::1"] {
                let e = p.admit(host, 443).await.unwrap_err();
                assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{host}");
                assert!(e.to_string().contains("refuses everything"), "{e}");
            }
        }
        assert!(!ExitPolicy::default_internet().deny_all);
    }

    #[tokio::test]
    async fn swapped_rules_hold_for_the_next_connection_and_keep_open_ones() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut c, _)) = l.accept().await {
                tokio::spawn(async move {
                    let (mut r, mut w) = c.split();
                    let _ = tokio::io::copy(&mut r, &mut w).await;
                });
            }
        });
        // No rules: this test's own loopback server is reachable.
        let policy = LiveExitPolicy::from(Arc::new(ExitPolicy {
            deny_all: false,
            ..ExitPolicy::deny_all()
        }));
        let dial = this_machine(policy.clone());
        let mut open = dial("127.0.0.1".into(), port).await.unwrap();
        policy.store(ExitPolicy::default_internet());
        let e = dial("127.0.0.1".into(), port).await.err().unwrap();
        assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied);
        open.write_all(b"ping").await.unwrap();
        let mut back = [0u8; 4];
        open.read_exact(&mut back).await.unwrap();
        assert_eq!(&back, b"ping", "the open connection stays");
    }

    /// A local runtime whose one "instance" is a mock cua-spacesd.
    struct FakeRuntime(u16);

    #[async_trait::async_trait]
    impl cua_sandbox_core::LocalRuntime for FakeRuntime {
        fn backend(&self) -> String {
            "fake".into()
        }
        fn power_control(&self, _: &str) -> Option<cua_sandbox_core::PowerControl> {
            Some(cua_sandbox_core::PowerControl::Suspend)
        }
        async fn start(
            &self,
            spec: &cua_sandbox_core::LocalStartSpec,
        ) -> std::result::Result<cua_sandbox_core::LocalInstance, cua_sandbox_core::RuntimeError>
        {
            self.resume(&spec.name).await
        }
        async fn stop(&self, _: &str) -> std::result::Result<(), cua_sandbox_core::RuntimeError> {
            Ok(())
        }
        async fn resume(
            &self,
            name: &str,
        ) -> std::result::Result<cua_sandbox_core::LocalInstance, cua_sandbox_core::RuntimeError>
        {
            Ok(cua_sandbox_core::LocalInstance {
                name: name.into(),
                backend: "fake".into(),
                status: cua_sandbox_core::InstanceStatus::Running,
                endpoints: self.endpoints(name).await?,
            })
        }
        async fn list(
            &self,
        ) -> std::result::Result<Vec<cua_sandbox_core::LocalSummary>, cua_sandbox_core::RuntimeError>
        {
            Ok(vec![])
        }
        async fn status(
            &self,
            _: &str,
        ) -> std::result::Result<cua_sandbox_core::InstanceStatus, cua_sandbox_core::RuntimeError>
        {
            Ok(cua_sandbox_core::InstanceStatus::Running)
        }
        async fn delete(&self, _: &str) -> std::result::Result<(), cua_sandbox_core::RuntimeError> {
            Ok(())
        }
        async fn endpoints(
            &self,
            _: &str,
        ) -> std::result::Result<cua_sandbox_core::LocalEndpoints, cua_sandbox_core::RuntimeError>
        {
            Ok(cua_sandbox_core::LocalEndpoints {
                host: "127.0.0.1".into(),
                ports: [(3211u16, self.0)].into(),
                ..Default::default()
            })
        }
    }

    const KEY: &str = "local:exit-test";

    /// A running local Space with an exit through this computer, as if
    /// [`crate::Spaces::reconcile_exit`] had started it (the mock guest has
    /// no hotspot, so a restart ends the exit and says why).
    struct Running {
        spaces: crate::Spaces,
        _guest: cua_spacesd_client::testing::MockServer,
        _dirs: (tempfile::TempDir, tempfile::TempDir),
    }

    impl Running {
        async fn start() -> Running {
            let guest = cua_spacesd_client::testing::MockServer::start(Default::default()).await;
            guest.state.advertise(&["hotspot"]);
            let dirs = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let spaces = crate::Spaces::builder()
                .home(dirs.0.path())
                .sandboxes(
                    cua_sandbox_core::Sandboxes::builder()
                        .local(Arc::new(FakeRuntime(guest.addr.port())))
                        .state_dir(dirs.1.path())
                        .build(),
                )
                .build();
            spaces
                .create(crate::SpaceCreate {
                    on: Some(cua_sandbox_core::placement::On::Local),
                    image: Some("cua-e2e-local/linux:docker-local-arm64".into()),
                    spacesd: Some(true),
                    name: Some("exit-test".into()),
                    timeout: Some(std::time::Duration::from_secs(20)),
                    ..Default::default()
                })
                .await
                .unwrap()
                .ready()
                .unwrap();
            assert!(spaces.is_running(KEY));
            let t = Running {
                spaces,
                _guest: guest,
                _dirs: dirs,
            };
            t.save(through_here());
            t.serve("hs-1").await;
            t
        }

        fn save(&self, settings: NetworkSettings) {
            self.spaces
                .inner
                .registry
                .update_meta(KEY, |m| m.network = Some(settings))
                .unwrap();
        }

        /// Puts a served hotspot `id` and its exit in the tables; returns
        /// the policy its dialer would enforce.
        async fn serve(&self, id: &str) -> LiveExitPolicy {
            let space = self.spaces.space(KEY).await.unwrap();
            let hotspot = crate::hotspot::Hotspot::fake(space, id);
            let owner = hotspot.owner();
            self.put(hotspot).await;
            let settings = through_here();
            let policy = LiveExitPolicy::from(Arc::new(ExitPolicy::of(&settings).unwrap()));
            self.spaces.inner.exits.runs.lock().await.insert(
                KEY.into(),
                ExitRun {
                    via: EgressVia::ThisMachine,
                    bypass: exit_bypass(self.spaces.tree_suffix(KEY).as_deref()),
                    exit_settings: settings.exit_settings(),
                    policy: policy.clone(),
                    hotspot_owner: Some(owner),
                    note: None,
                },
            );
            policy
        }

        async fn put(&self, hotspot: crate::hotspot::Hotspot) {
            let mut map = self.spaces.inner.hotspots.lock().await;
            map.insert(KEY.into(), hotspot);
        }

        /// Replaces the hotspot with another start's, which the guest gave
        /// the same id.
        async fn replace(&self, id: &str) -> u64 {
            let space = self.spaces.space(KEY).await.unwrap();
            let hotspot = crate::hotspot::Hotspot::fake(space, id);
            let owner = hotspot.owner();
            self.put(hotspot).await;
            owner
        }

        async fn owner(&self) -> Option<u64> {
            let map = self.spaces.inner.hotspots.lock().await;
            map.get(KEY).map(|h| h.owner())
        }

        async fn hotspot(&self) -> Option<String> {
            let map = self.spaces.inner.hotspots.lock().await;
            map.get(KEY).map(|h| h.id().to_string())
        }

        async fn run(&self) -> Option<ExitRun> {
            self.spaces.inner.exits.runs.lock().await.get(KEY).cloned()
        }
    }

    fn through_here() -> NetworkSettings {
        NetworkSettings {
            via: Some(EgressVia::ThisMachine),
            ..NetworkSettings::internet()
        }
    }

    #[tokio::test]
    async fn changed_rules_reach_a_running_exit_without_a_restart() {
        let t = Running::start().await;
        let policy = t.serve("hs-1").await;
        assert!(policy.admit("1.1.1.1", 443).await.is_ok());
        let mut s = through_here();
        s.custom.deny = vec!["1.1.1.1".into()];
        t.save(s);
        t.spaces.reconcile_exit(KEY).await.unwrap();
        assert!(policy.admit("1.1.1.1", 443).await.is_err(), "now denied");
        assert!(policy.admit("8.8.8.8", 443).await.is_ok());
        assert_eq!(t.hotspot().await.as_deref(), Some("hs-1"), "not restarted");

        // Rules that don't compile (localhost without ports) close it...
        t.save(NetworkSettings {
            preset: cua_vmm::network::NetworkPreset::Localhost,
            ..through_here()
        });
        t.spaces.reconcile_exit(KEY).await.unwrap();
        assert!(policy.load().deny_all);
        assert!(t.run().await.unwrap().note.is_some(), "and say so");
        // ... until they are fixed.
        t.save(through_here());
        t.spaces.reconcile_exit(KEY).await.unwrap();
        assert!(policy.admit("1.1.1.1", 443).await.is_ok());
        assert_eq!(t.run().await.unwrap().note, None);
        assert_eq!(t.hotspot().await.as_deref(), Some("hs-1"));
    }

    #[tokio::test]
    async fn a_new_exit_or_bypass_restarts_and_closes_the_old_one() {
        let t = Running::start().await;
        // Another way out.
        let old = t.serve("hs-1").await;
        let proxy = EgressVia::Socks5("socks5://127.0.0.1:9".into());
        t.save(NetworkSettings {
            via: Some(proxy.clone()),
            ..through_here()
        });
        t.spaces.reconcile_exit(KEY).await.unwrap();
        assert!(old.load().deny_all, "the old dialer is closed");
        assert_eq!(t.hotspot().await, None, "the old hotspot is gone");
        let run = t.run().await.unwrap();
        assert_eq!(run.via, proxy);
        assert!(run.note.is_some(), "the mock guest can't start one");

        // Another bypass list.
        t.save(through_here());
        let old = t.serve("hs-2").await;
        let bypass = exit_bypass(t.spaces.tree_suffix(KEY).as_deref());
        if let Some(run) = t.spaces.inner.exits.runs.lock().await.get_mut(KEY) {
            run.bypass.pop();
        }
        t.spaces.reconcile_exit(KEY).await.unwrap();
        assert!(old.load().deny_all);
        assert_eq!(t.hotspot().await, None);
        assert_eq!(t.run().await.unwrap().bypass, bypass);

        // No exit any more.
        let old = t.serve("hs-3").await;
        t.save(NetworkSettings::none());
        t.spaces.reconcile_exit(KEY).await.unwrap();
        assert!(old.load().deny_all);
        assert_eq!(t.hotspot().await, None);
        assert!(t.run().await.is_none());
    }

    #[tokio::test]
    async fn a_replaced_hotspot_ends_the_exit_it_belonged_to() {
        let t = Running::start().await;
        // Its rules changed too: they must not go to the exit that is over.
        let old = t.serve("hs-1").await;
        let manual = t.replace("hs-1").await;
        let mut s = through_here();
        s.custom.deny = vec!["1.1.1.1".into()];
        t.save(s);
        t.spaces.reconcile_exit(KEY).await.unwrap();
        assert!(old.load().deny_all, "closed, not given the new rules");
        assert!(t.run().await.is_none());
        assert!(t.spaces.exits().await.is_empty(), "not reported as active");
        assert_eq!(t.owner().await, Some(manual), "left alone");
        t.spaces.reconcile_exit(KEY).await.unwrap();
        assert_eq!(t.owner().await, Some(manual), "and it stays");
        assert!(t.run().await.is_none());

        // The same when the Space has no exit any more.
        let old = t.serve("hs-2").await;
        let manual = t.replace("hs-2").await;
        t.save(NetworkSettings::none());
        t.spaces.reconcile_exit(KEY).await.unwrap();
        assert!(old.load().deny_all);
        assert!(t.run().await.is_none());
        assert_eq!(t.owner().await, Some(manual));
    }

    #[tokio::test]
    async fn a_hotspot_started_by_hand_retires_the_exit_in_its_turn() {
        let t = Running::start().await;
        let old = t.serve("hs-1").await;
        let turn = t.spaces.inner.exits.turn(KEY).await;
        let (spaces, wait) = (t.spaces.clone(), std::time::Duration::from_millis(100));
        let mut start =
            tokio::spawn(async move { spaces.hotspot_start(KEY, Default::default()).await });
        assert!(tokio::time::timeout(wait, &mut start).await.is_err());
        assert!(!old.load().deny_all, "still waiting");
        drop(turn);
        // The mock guest can't start one; the exit is closed by then.
        assert!(start.await.unwrap().is_err());
        assert!(old.load().deny_all);
        assert!(t.run().await.is_none());
    }

    /// Saves `settings` for `guest`'s Space the way another process does:
    /// through a registry of its own on the same files.
    fn save_elsewhere(guest: &Guest, settings: NetworkSettings) {
        let home = guest.spaces.registry().meta_path();
        crate::registry::Registry::new(home.parent().unwrap())
            .update_meta(&guest.key, |m| m.network = Some(settings))
            .unwrap();
    }

    /// Internet only, and this computer's loopback (this test's server).
    fn with_loopback() -> NetworkSettings {
        let mut s = NetworkSettings::internet();
        s.preset = cua_vmm::network::NetworkPreset::Custom;
        s.custom_base = cua_vmm::network::NetworkPreset::Internet;
        s.custom.allow = vec!["127.0.0.1".into()];
        s
    }

    fn refused(frame: Frame) -> String {
        match frame {
            Frame::OpenErr { reason, .. } => reason,
            other => panic!("not refused: {other:?}"),
        }
    }

    #[tokio::test]
    async fn changed_rules_reach_a_hotspot_started_by_hand() {
        let mut guest = Guest::start().await;
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = server.local_addr().unwrap().port();
        save_elsewhere(&guest, with_loopback());
        guest
            .spaces
            .hotspot_start(&guest.key, HotspotOptions::default())
            .await
            .unwrap();
        let mut ws = guest.socket().await;
        assert_eq!(open(&mut ws, 1, port).await, Frame::OpenOk { stream: 1 });
        let (mut served, _) = within(server.accept()).await.unwrap();

        // No reconcile runs here: the change itself is enough.
        save_elsewhere(&guest, NetworkSettings::internet());
        refused(open(&mut ws, 2, port).await);
        save_elsewhere(&guest, NetworkSettings::none());
        refused(open(&mut ws, 3, port).await);

        // The open connection stays.
        let bytes = b"ping".to_vec();
        send(&mut ws, Frame::Data { stream: 1, bytes }).await;
        let mut got = [0u8; 4];
        within(served.read_exact(&mut got)).await.unwrap();
        assert_eq!(&got, b"ping");

        save_elsewhere(&guest, with_loopback());
        assert_eq!(open(&mut ws, 4, port).await, Frame::OpenOk { stream: 4 });
    }

    #[tokio::test]
    async fn a_network_change_on_the_same_spaces_reaches_a_hotspot_started_by_hand() {
        let mut guest = Guest::start().await;
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = server.local_addr().unwrap().port();
        let (spaces, key) = (guest.spaces.clone(), guest.key.clone());
        spaces
            .set_network(&key, &with_loopback(), false, false)
            .await
            .unwrap();
        spaces
            .hotspot_start(&key, Default::default())
            .await
            .unwrap();
        let mut ws = guest.socket().await;
        assert_eq!(open(&mut ws, 1, port).await, Frame::OpenOk { stream: 1 });
        spaces
            .set_network(&key, &NetworkSettings::internet(), false, false)
            .await
            .unwrap();
        refused(open(&mut ws, 2, port).await);
    }

    /// The agent's `network_set` on `space`; why it was refused, if it was.
    #[cfg(feature = "mcp")]
    async fn agent_sets(
        spaces: &crate::Spaces,
        space: &str,
        mut args: serde_json::Value,
    ) -> std::result::Result<(), String> {
        args["space"] = space.into();
        let out = crate::mcp::McpServer::new(spaces.clone())
            .call("network_set", args)
            .await;
        if out.is_error {
            return Err(format!("{:?}", out.content));
        }
        Ok(())
    }

    #[cfg(feature = "mcp")]
    #[tokio::test]
    async fn an_agent_never_loosens_a_space_or_the_ones_below_it() {
        use serde_json::json;
        let guest = Guest::start().await;
        let (spaces, key) = (guest.spaces.clone(), guest.key.clone());
        let registry = spaces.registry();
        let saved = |id: &str| registry.meta(id).unwrap().network.unwrap();
        let blocked = custom(NetworkPreset::Internet, &[], &["bad.example"]);
        save_elsewhere(&guest, blocked.clone());
        let e = agent_sets(&spaces, &key, json!({"network": "internet"}))
            .await
            .unwrap_err();
        assert!(e.contains("Unblocking bad.example"), "{e}");
        assert_eq!(saved(&key), blocked);

        // A child the user closed stays closed when the change is for the tree.
        let child = "local:child";
        let below = |s: NetworkSettings| {
            registry
                .update_meta(child, |m| {
                    m.parent = Some(key.clone());
                    m.root = Some(key.clone());
                    m.network = Some(s);
                })
                .unwrap()
        };
        below(NetworkSettings::none());
        let same = json!({"network": "internet", "deny": ["bad.example"], "tree": true});
        let e = agent_sets(&spaces, &key, same).await.unwrap_err();
        assert!(e.contains(child), "{e}");
        assert_eq!(saved(child), NetworkSettings::none());

        // Nor is the exit the user gave it traded for its parent's.
        registry
            .update_meta("local:gateway", |m| m.root = Some(key.clone()))
            .unwrap();
        below(through_here());
        let moved = json!({
            "network": "internet", "deny": ["bad.example"], "via": "space:local:gateway",
        });
        let e = agent_sets(&spaces, &key, moved).await.unwrap_err();
        assert!(e.contains(child), "{e}");
        assert_eq!(saved(child), through_here());
        assert_eq!(saved(&key), blocked);

        // Closing a Space is always the agent's to do, its exit with it.
        registry.remove(child).unwrap();
        save_elsewhere(&guest, through_here());
        agent_sets(&spaces, &key, json!({"network": "none"}))
            .await
            .unwrap();
        assert_eq!(saved(&key), NetworkSettings::none());

        // Rules that can't be read are not the default ones.
        std::fs::write(registry.meta_path(), "{ damaged").unwrap();
        assert!(
            agent_sets(&spaces, &key, json!({"network": "internet"}))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn an_egress_policy_keeps_the_rules_by_name_and_the_parents() {
        let guest = Guest::start().await;
        let (spaces, key) = (guest.spaces.clone(), guest.key.clone());
        let registry = spaces.registry();
        save_elsewhere(
            &guest,
            custom(NetworkPreset::Internet, &[], &["bad.example"]),
        );
        let deny = |list: &[&str]| cua_vmm::egress::EgressPolicy {
            deny: list.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        };
        spaces.set_egress(&key, &deny(&["8.8.8.8"])).await.unwrap();
        let saved = || registry.meta(&key).unwrap().network.unwrap().custom;
        assert_eq!(saved().deny, ["8.8.8.8", "bad.example"]);
        assert_eq!(spaces.egress(&key), deny(&["8.8.8.8"]));
        spaces.set_egress(&key, &deny(&[])).await.unwrap();
        assert_eq!(saved().deny, ["bad.example"]);

        registry
            .update_meta("local:parent", |m| {
                m.network = Some(custom(NetworkPreset::Internet, &[], &["9.9.9.9"]))
            })
            .unwrap();
        registry
            .update_meta(&key, |m| m.parent = Some("local:parent".into()))
            .unwrap();
        spaces.set_egress(&key, &deny(&["8.8.8.8"])).await.unwrap();
        assert!(saved().deny.contains(&"9.9.9.9".to_string()));
    }

    #[tokio::test]
    async fn a_hotspot_started_by_hand_fails_closed_without_rules_it_can_trust() {
        let mut guest = Guest::start().await;
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = server.local_addr().unwrap().port();
        save_elsewhere(&guest, with_loopback());
        let (spaces, key) = (guest.spaces.clone(), guest.key.clone());
        let seen = Arc::default();
        spaces
            .hotspot_start(&key, Default::default())
            .await
            .unwrap();
        let mut ws = guest.socket().await;
        assert_eq!(open(&mut ws, 1, port).await, Frame::OpenOk { stream: 1 });

        // Rules that don't compile (localhost without ports).
        let broken = NetworkSettings::preset(cua_vmm::network::NetworkPreset::Localhost);
        save_elsewhere(&guest, broken.clone());
        let why = refused(open(&mut ws, 2, port).await);
        assert!(why.contains("can't be applied"), "{why}");
        // Not even what Internet only would let through.
        let e = spaces
            .admit_saved(&key, &seen, "1.1.1.1", 443)
            .await
            .unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied);

        // A damaged record, and one that can't be read at all.
        let path = spaces.registry().meta_path();
        let good = std::fs::read(&path).unwrap();
        for bytes in [&b"{ damaged"[..], b""] {
            std::fs::write(&path, bytes).unwrap();
            refused(open(&mut ws, 3, port).await);
            let e = spaces
                .admit_saved(&key, &seen, "1.1.1.1", 443)
                .await
                .unwrap_err();
            assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied);
            // Nothing written meanwhile turns it into a record without rules.
            assert!(
                spaces
                    .registry()
                    .update_meta("local:b", |m| m.depth = 1)
                    .is_err()
            );
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        }
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        refused(open(&mut ws, 4, port).await);
        std::fs::remove_dir(&path).unwrap();

        // Fixed.
        std::fs::write(&path, &good).unwrap();
        save_elsewhere(&guest, with_loopback());
        assert_eq!(open(&mut ws, 5, port).await, Frame::OpenOk { stream: 5 });
    }

    #[tokio::test]
    async fn a_hotspot_without_rules_it_can_trust_is_not_started() {
        let t = Running::start().await;
        let policy = t.serve("hs-1").await;
        let owner = t.owner().await;
        t.save(NetworkSettings {
            preset: cua_vmm::network::NetworkPreset::Localhost,
            ..through_here()
        });
        assert!(
            t.spaces
                .hotspot_start(KEY, Default::default())
                .await
                .is_err()
        );
        std::fs::write(t.spaces.registry().meta_path(), "{ damaged").unwrap();
        let e = t.spaces.hotspot_start(KEY, Default::default()).await;
        assert!(e.unwrap_err().to_string().contains("space-meta.json"));
        // The exit it would have replaced is as it was.
        assert_eq!(t.owner().await, owner);
        assert!(!policy.load().deny_all);
        assert!(t.run().await.is_some());
    }

    /// Asks the hotspot behind `ws` for an address Internet only lets
    /// through; returns why it was refused.
    async fn internet_refused(ws: &mut crate::host_ports::tests::GuestSocket) -> String {
        let (stream, host, port) = (9, "1.1.1.1".to_string(), 443);
        send(ws, Frame::Open { stream, host, port }).await;
        refused(crate::host_ports::tests::next(ws).await)
    }

    #[tokio::test]
    async fn a_hotspot_started_by_hand_refuses_when_its_rules_are_gone() {
        let mut guest = Guest::start().await;
        save_elsewhere(&guest, with_loopback());
        let (spaces, key) = (guest.spaces.clone(), guest.key.clone());
        spaces
            .hotspot_start(&key, Default::default())
            .await
            .unwrap();
        let mut ws = guest.socket().await;
        let path = spaces.registry().meta_path();
        let good = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let why = internet_refused(&mut ws).await;
        assert!(why.contains("space-meta.json is missing"), "{why}");

        // A record made again for something else has no rules to trust.
        spaces.registry().ensure_uid(&key).unwrap();
        let why = internet_refused(&mut ws).await;
        assert!(why.contains("no longer has the rules"), "{why}");
        let e = spaces.hotspot_start(&key, Default::default()).await;
        let e = e.unwrap_err().to_string();
        assert!(e.contains("has no network rules"), "{e}");

        // Restored.
        std::fs::write(&path, &good).unwrap();
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = server.local_addr().unwrap().port();
        assert_eq!(open(&mut ws, 1, port).await, Frame::OpenOk { stream: 1 });
    }

    #[tokio::test]
    async fn a_hotspot_is_not_started_without_the_rules_file() {
        let t = Running::start().await;
        let policy = t.serve("hs-1").await;
        let owner = t.owner().await;
        std::fs::remove_file(t.spaces.registry().meta_path()).unwrap();
        let e = t.spaces.hotspot_start(KEY, Default::default()).await;
        assert!(e.unwrap_err().to_string().contains("space-meta.json"));
        // The exit it would have replaced is as it was.
        assert_eq!(t.owner().await, owner);
        assert!(!policy.load().deny_all);
        assert!(t.run().await.is_some());
    }

    #[tokio::test]
    async fn a_space_removed_elsewhere_closes_the_hotspot_started_by_hand() {
        let mut guest = Guest::start().await;
        save_elsewhere(&guest, NetworkSettings::internet());
        let (spaces, key) = (guest.spaces.clone(), guest.key.clone());
        spaces
            .hotspot_start(&key, Default::default())
            .await
            .unwrap();
        let mut ws = guest.socket().await;
        let home = spaces.registry().dir();
        crate::registry::Registry::new(home).remove(&key).unwrap();
        let why = internet_refused(&mut ws).await;
        assert!(why.contains("can't be applied"), "{why}");
        assert!(
            spaces
                .hotspot_start(&key, Default::default())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn a_space_with_the_default_rules_has_them_until_it_is_removed() {
        let home = tempfile::tempdir().unwrap();
        let spaces = crate::Spaces::builder().home(home.path()).build();
        let elsewhere = crate::registry::Registry::new(home.path());
        let add = |id: &str| {
            let space = cua_proto::daemon::v1::Space {
                id: id.into(),
                ..Default::default()
            };
            elsewhere.upsert(space, Default::default()).unwrap();
        };
        let denied = async |key: &str, seen: &Arc<Mutex<SavedSeen>>| {
            let e = spaces.admit_saved(key, seen, "1.1.1.1", 443).await;
            let e = e.unwrap_err();
            assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
        };

        // Never recorded anywhere, and no file at all.
        let (key, seen) = ("relay:m1", Arc::default());
        let ok = spaces.admit_saved(key, &seen, "1.1.1.1", 443).await;
        assert!(ok.is_ok());
        let lan = spaces.admit_saved(key, &seen, "192.168.1.20", 80).await;
        assert!(lan.is_err(), "the default rules apply");

        // Registered meanwhile, then removed: `seen` follows.
        add(key);
        let ok = spaces.admit_saved(key, &seen, "1.1.1.1", 443).await;
        assert!(ok.is_ok());
        elsewhere.remove(key).unwrap();
        denied(key, &seen).await;
        // Another Space of that name is not the one the hotspot is for.
        add(key);
        denied(key, &seen).await;

        // Registered without a record: the entry alone counts.
        for key in ["relay:m2", "direct:127.0.0.1:9"] {
            add(key);
            elsewhere
                .update_meta(key, |m| *m = Default::default())
                .unwrap();
            assert!(elsewhere.meta(key).is_none());
            let seen = Arc::default();
            let ok = spaces.admit_saved(key, &seen, "1.1.1.1", 443).await;
            assert!(ok.is_ok(), "{key}");
            elsewhere.remove(key).unwrap();
            denied(key, &seen).await;
        }
        // Removed before the start: a cached connection is not enough.
        denied("direct:127.0.0.1:9", &Arc::default()).await;
    }

    #[tokio::test]
    async fn a_space_without_network_looks_up_no_name() {
        let guest = Guest::start().await;
        let mut nothing_allowed = NetworkSettings::none();
        nothing_allowed.preset = cua_vmm::network::NetworkPreset::Custom;
        nothing_allowed.custom_base = cua_vmm::network::NetworkPreset::None;
        for settings in [NetworkSettings::none(), nothing_allowed.clone()] {
            save_elsewhere(&guest, settings);
            // `.invalid` never resolves: a lookup would fail with another
            // kind of error.
            let e = guest
                .spaces
                .admit_saved(&guest.key, &Arc::default(), "nowhere.invalid", 443)
                .await
                .unwrap_err();
            assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied);
            assert!(e.to_string().contains("refuses everything"), "{e}");
        }
        // One allowed destination still passes.
        nothing_allowed.custom.allow = vec!["1.1.1.1".into()];
        let p = ExitPolicy::of(&nothing_allowed).unwrap();
        assert!(p.admit("1.1.1.1", 443).await.is_ok());
        assert!(p.admit("8.8.8.8", 443).await.is_err());
    }

    #[tokio::test]
    async fn an_exit_and_a_hotspot_started_by_hand_take_each_others_place() {
        let mut guest = Guest::start().await;
        let (spaces, key) = (guest.spaces.clone(), guest.key.clone());
        let owner = async || {
            let map = spaces.inner.hotspots.lock().await;
            map.get(&key).map(|h| h.owner())
        };
        let run = async || spaces.inner.exits.runs.lock().await.get(&key).cloned();
        save_elsewhere(&guest, through_here());
        spaces.reconcile_exit(&key).await.unwrap();
        let exit = run().await.unwrap();
        assert_eq!((exit.hotspot_owner, &exit.note), (owner().await, &None));
        let _exit_socket = guest.socket().await;

        // By hand: the exit is closed, and a reconcile leaves it at that.
        spaces
            .hotspot_start(&key, Default::default())
            .await
            .unwrap();
        let mut ws = guest.socket().await;
        let manual = owner().await;
        assert!(manual.is_some() && manual != exit.hotspot_owner);
        assert!(exit.policy.load().deny_all);
        assert!(run().await.is_none());
        save_elsewhere(
            &guest,
            NetworkSettings {
                via: Some(EgressVia::ThisMachine),
                ..with_loopback()
            },
        );
        spaces.reconcile_exit(&key).await.unwrap();
        assert_eq!(owner().await, manual);
        assert!(run().await.is_none());
        assert!(
            exit.policy.load().deny_all,
            "the new rules are not the old exit's"
        );
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = server.local_addr().unwrap().port();
        assert_eq!(open(&mut ws, 1, port).await, Frame::OpenOk { stream: 1 });

        // Stopped: the saved exit comes back, on a hotspot of its own.
        spaces.hotspot_stop(Some(&key)).await.unwrap();
        spaces.reconcile_exit(&key).await.unwrap();
        let again = run().await.unwrap();
        assert_eq!(again.hotspot_owner, owner().await);
        assert!(again.hotspot_owner.is_some() && again.hotspot_owner != manual);
    }

    #[tokio::test]
    async fn an_exit_that_cannot_be_replaced_is_not_reported() {
        let t = Running::start().await;
        let old = t.serve("hs-1").await;
        let via = EgressVia::Socks5("not a proxy".into());
        let settings = through_here().exit_settings();
        let r = t.spaces.restart_exit(KEY, via, vec![], settings).await;
        assert!(r.is_err());
        assert!(old.load().deny_all);
        assert_eq!(t.hotspot().await, None);
        assert!(t.spaces.exits().await.is_empty());
    }

    #[tokio::test]
    async fn an_exit_restarts_only_when_the_guest_or_the_way_out_changed() {
        let settings = through_here().exit_settings();
        let bypass = exit_bypass(Some("tree"));
        let here = EgressVia::ThisMachine;
        let run = ExitRun {
            via: here.clone(),
            bypass: bypass.clone(),
            exit_settings: settings.clone(),
            policy: Arc::new(ExitPolicy::default_internet()).into(),
            hotspot_owner: None,
            note: None,
        };
        let none = NetworkSettings::none();
        let other = exit_bypass(Some("other"));
        let there = EgressVia::Space("local:b".into());
        assert_eq!(run.step(&here, &bypass, &settings, true), ExitStep::Keep);
        assert_eq!(run.step(&here, &bypass, &none, true), ExitStep::Swap);
        for (via, bypass, alive) in [
            (&there, &bypass, true),
            (&here, &other, true),
            (&here, &bypass, false),
        ] {
            assert_eq!(run.step(via, bypass, &none, alive), ExitStep::Restart);
        }
    }

    #[tokio::test]
    async fn reconciles_of_one_space_take_turns() {
        let t = Running::start().await;
        let policy = t.serve("hs-1").await;
        let mut s = through_here();
        s.custom.deny = vec!["1.1.1.1".into()];
        t.save(s);
        let turn = t.spaces.inner.exits.turn(KEY).await;
        let (spaces, wait) = (t.spaces.clone(), std::time::Duration::from_millis(100));
        let mut waiting = tokio::spawn(async move { spaces.reconcile_exit(KEY).await });
        assert!(tokio::time::timeout(wait, &mut waiting).await.is_err());
        assert!(policy.admit("1.1.1.1", 443).await.is_ok(), "still waiting");
        // Another Space does not wait.
        t.spaces.reconcile_exit("local:other").await.unwrap();
        // It reads the settings in its turn: the last change wins.
        let mut s = through_here();
        s.custom.deny = vec!["8.8.8.8".into()];
        t.save(s);
        drop(turn);
        waiting.await.unwrap().unwrap();
        assert!(policy.admit("1.1.1.1", 443).await.is_ok());
        assert!(policy.admit("8.8.8.8", 443).await.is_err());
    }

    #[test]
    fn linux_vms_get_tree_names_in_their_hosts_file() {
        let t = serde_json::json!({"tree": {"members": [
            {"name": "me.app", "address": "198.19.0.1", "relation": "self"},
            {"name": "db.app", "address": "198.19.0.2", "relation": "member"},
            {"name": "worker.app", "address": "198.19.7.1", "relation": "member", "machine": "studio"},
            {"name": "web.app", "relation": "member"},
            {"name": "evil'; rm -rf /", "address": "198.19.0.9", "relation": "member"},
            {"name": "odd.app", "address": "not an address", "relation": "member"},
        ]}});
        let e = hosts_entries(&t);
        assert_eq!(
            e,
            vec![
                ("198.19.0.2".to_string(), "db.app".to_string()),
                ("198.19.7.1".to_string(), "worker.app".to_string()),
            ],
            "other members with an address and a plain name"
        );
        let s = hosts_script(&e);
        assert!(s.contains("# cua-tree begin"));
        assert!(
            s.contains("printf '%s %s\\n' '198.19.7.1' 'worker.app'"),
            "{s}"
        );
        assert!(s.contains("cat \"$t\" > \"$f\""), "in place: {s}");
        // No members left: the block is removed, nothing is added.
        let none = hosts_script(&[]);
        assert!(none.contains("sed '/^# cua-tree begin$/,/^# cua-tree end$/d'"));
        assert!(!none.contains("printf"), "{none}");
    }

    /// A SOCKS5 server on loopback that answers each CONNECT with the next of
    /// `replies` and passes on the request as it came: the address type, the
    /// address and the port.
    async fn fake_socks(
        login: Option<(&'static str, &'static str)>,
        replies: &'static [u8],
    ) -> (SocketAddr, tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>) {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            for reply in replies {
                let (mut c, _) = l.accept().await.unwrap();
                let mut hello = [0u8; 2];
                c.read_exact(&mut hello).await.unwrap();
                let mut methods = vec![0u8; usize::from(hello[1])];
                c.read_exact(&mut methods).await.unwrap();
                if let Some((user, pass)) = login {
                    c.write_all(&[5, 2]).await.unwrap();
                    let mut want = vec![1, user.len() as u8];
                    want.extend_from_slice(user.as_bytes());
                    want.push(pass.len() as u8);
                    want.extend_from_slice(pass.as_bytes());
                    let mut got = vec![0u8; want.len()];
                    c.read_exact(&mut got).await.unwrap();
                    let ok = got == want;
                    c.write_all(&[1, u8::from(!ok)]).await.unwrap();
                    if !ok {
                        continue;
                    }
                } else {
                    c.write_all(&[5, 0]).await.unwrap();
                }
                let mut head = [0u8; 4];
                c.read_exact(&mut head).await.unwrap();
                let mut seen = vec![head[3]];
                let len = match head[3] {
                    1 => 4,
                    4 => 16,
                    3 => usize::from(c.read_u8().await.unwrap()),
                    other => panic!("address type {other}"),
                };
                let mut rest = vec![0u8; len + 2];
                c.read_exact(&mut rest).await.unwrap();
                seen.extend_from_slice(&rest);
                tx.send(seen).unwrap();
                c.write_all(&[5, *reply, 0, 1, 0, 0, 0, 0, 0, 0])
                    .await
                    .unwrap();
            }
        });
        (addr, rx)
    }

    /// The request [`fake_socks`] passes on for `addr`.
    fn asked_for(addr: &str) -> Vec<u8> {
        let addr: SocketAddr = addr.parse().unwrap();
        let mut v = match addr.ip() {
            IpAddr::V4(ip) => [&[1][..], &ip.octets()].concat(),
            IpAddr::V6(ip) => [&[4][..], &ip.octets()].concat(),
        };
        v.extend_from_slice(&addr.port().to_be_bytes());
        v
    }

    #[tokio::test]
    async fn a_socks5_exit_is_given_the_checked_address_not_the_name() {
        let (proxy, mut asked) = fake_socks(None, &[0, 0, 0, 0]).await;
        let mut s = with_loopback();
        s.custom.allow.push("::1".into());
        let policy = Arc::new(ExitPolicy::of(&s).unwrap());
        let dial = socks5(policy.clone(), format!("socks5://{proxy}")).unwrap();
        // A name goes out as the address it was checked by.
        let checked = policy.admit("localhost", 443).await.unwrap();
        dial("localhost".into(), 443).await.unwrap();
        let sent = asked.recv().await.unwrap();
        assert_eq!(sent, asked_for(&checked[0].to_string()));
        assert_ne!(sent[0], 3, "never as a name");
        // Literal addresses, IPv6 as address type 4.
        dial("1.1.1.1".into(), 80).await.unwrap();
        assert_eq!(asked.recv().await.unwrap(), asked_for("1.1.1.1:80"));
        dial("2606:4700:4700::1111".into(), 443).await.unwrap();
        assert_eq!(
            asked.recv().await.unwrap(),
            asked_for("[2606:4700:4700::1111]:443")
        );
        // What the rules refuse never reaches the proxy.
        let e = dial("169.254.169.254".into(), 80).await.err().unwrap();
        assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(asked.try_recv().is_err());
    }

    #[tokio::test]
    async fn the_next_checked_address_is_asked_when_one_is_refused() {
        let addrs: Vec<SocketAddr> = ["[2001:db8::1]:443", "[::ffff:192.0.2.7]:443"]
            .iter()
            .map(|a| a.parse().unwrap())
            .collect();
        let (proxy, mut asked) = fake_socks(None, &[4, 0]).await;
        socks5_dial(&addrs, None, None, || tokio::net::TcpStream::connect(proxy))
            .await
            .unwrap();
        assert_eq!(asked.recv().await.unwrap(), asked_for("[2001:db8::1]:443"));
        assert_eq!(
            asked.recv().await.unwrap(),
            asked_for("192.0.2.7:443"),
            "an IPv4-mapped address goes out as IPv4"
        );
        // Every address refused: the last answer is the error.
        let (proxy, _asked) = fake_socks(None, &[4, 5]).await;
        let e = socks5_dial(&addrs, None, None, || tokio::net::TcpStream::connect(proxy))
            .await
            .unwrap_err();
        assert!(e.to_string().contains("code 5"), "{e}");
    }

    #[tokio::test]
    async fn a_socks5_login_is_sent_and_a_refused_one_is_not_repeated() {
        let addrs: Vec<SocketAddr> = ["192.0.2.1:80", "192.0.2.2:80"]
            .iter()
            .map(|a| a.parse().unwrap())
            .collect();
        let (proxy, mut asked) = fake_socks(Some(("u", "p")), &[0]).await;
        let tries = std::sync::atomic::AtomicUsize::new(0);
        let open = || {
            tries.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tokio::net::TcpStream::connect(proxy)
        };
        socks5_dial(&addrs, Some("u"), Some("p"), open)
            .await
            .unwrap();
        assert_eq!(asked.recv().await.unwrap(), asked_for("192.0.2.1:80"));
        assert_eq!(tries.load(std::sync::atomic::Ordering::SeqCst), 1);

        let (proxy, mut asked) = fake_socks(Some(("u", "p")), &[0, 0]).await;
        let tries = std::sync::atomic::AtomicUsize::new(0);
        let open = || {
            tries.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tokio::net::TcpStream::connect(proxy)
        };
        let e = socks5_dial(&addrs, Some("u"), Some("x"), open)
            .await
            .unwrap_err();
        assert!(e.to_string().contains("username and password"), "{e}");
        assert_eq!(tries.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(asked.try_recv().is_err());
    }
}
