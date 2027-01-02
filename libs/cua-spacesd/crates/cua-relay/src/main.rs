// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua-relay`: public rendezvous for cua-spacesd machines behind NAT.

use std::net::SocketAddr;
use std::time::Duration;

use clap::Parser;
use cua_relay::server::{Relay, RelayConfig};

// jemalloc, not the system allocator: see the comment in Cargo.toml and
// `cua_relay::process_memory`.
#[cfg(all(unix, feature = "jemalloc"))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// Reverse-tunnel relay for cua-spacesd.
#[derive(Parser, Debug)]
#[command(name = "cua-relay", version, about)]
struct Args {
    /// Listen address (terminate TLS in front of the relay).
    #[arg(long, env = "CUA_RELAY_LISTEN", default_value = "0.0.0.0:8080")]
    listen: SocketAddr,
    /// Comma-separated registration tokens for computers.
    #[arg(long, env = "CUA_RELAY_TOKENS", hide_env_values = true)]
    tokens: Option<String>,
    /// File with one computer registration token per line.
    #[arg(long, env = "CUA_RELAY_TOKEN_FILE")]
    token_file: Option<std::path::PathBuf>,
    /// Token for GET /relay/v1/machines.
    #[arg(long, env = "CUA_RELAY_ADMIN_TOKEN", hide_env_values = true)]
    admin_token: Option<String>,
    /// Host-mode domain: `<computer-id>.<domain>` routes to that computer.
    #[arg(long, env = "CUA_RELAY_HOST_DOMAIN")]
    host_domain: Option<String>,
    /// With a host domain, keep serving `/m/<computer-id>/…` on the main
    /// origin too (`on` / `off`): for clients that build path-mode URLs
    /// themselves. Browsers that open a path-mode share link are sent to
    /// the share's own origin.
    #[arg(long, env = "CUA_RELAY_KEEP_PATH_MODE", default_value = "off")]
    keep_path_mode: String,
    /// Public TCP shares: the port pool (`26000-26063`). Unset: off.
    #[arg(long, env = "CUA_RELAY_TCP_PORTS")]
    tcp_ports: Option<String>,
    /// Public TCP shares: the host people connect to (`tcp.m.cua.sh`).
    #[arg(long, env = "CUA_RELAY_TCP_HOST")]
    tcp_host: Option<String>,
    /// Public TCP shares: the address the port listeners bind.
    #[arg(long, env = "CUA_RELAY_TCP_LISTEN", default_value = "0.0.0.0")]
    tcp_listen: std::net::IpAddr,
    /// Public TCP shares: every connection starts with a PROXY protocol v2
    /// header from the TCP proxy in front (`on` / `off`).
    #[arg(long, env = "CUA_RELAY_TCP_PROXY_PROTOCOL", default_value = "off")]
    tcp_proxy_protocol: String,
    /// Public TCP shares one account may hold at once.
    #[arg(long, env = "CUA_RELAY_TCP_PER_ACCOUNT", default_value_t = 2)]
    tcp_per_account: usize,
    /// Public TCP shares one computer may hold at once.
    #[arg(long, env = "CUA_RELAY_TCP_PER_MACHINE", default_value_t = 4)]
    tcp_per_machine: usize,
    /// New connections per second from one address (all TCP shares).
    #[arg(long, env = "CUA_RELAY_TCP_CONN_RPS_PER_IP", default_value_t = 2.0)]
    tcp_conn_rps_per_ip: f64,
    /// Burst of new connections from one address.
    #[arg(long, env = "CUA_RELAY_TCP_CONN_BURST_PER_IP", default_value_t = 10.0)]
    tcp_conn_burst_per_ip: f64,
    /// Open connections one TCP share carries at once.
    #[arg(long, env = "CUA_RELAY_TCP_MAX_CONNS", default_value_t = 64)]
    tcp_max_conns: u32,
    /// Bytes per second one TCP share carries (both directions).
    #[arg(long, env = "CUA_RELAY_TCP_BYTES_PER_SEC", default_value_t = 4 << 20)]
    tcp_bytes_per_sec: u64,
    /// Longest TCP share, in hours.
    #[arg(long, env = "CUA_RELAY_TCP_MAX_TTL_HOURS", default_value_t = 24)]
    tcp_max_ttl_hours: u64,
    /// Domain of TCP shares' SRV names (`m.cua.sh`). Unset: no SRV records.
    #[arg(long, env = "CUA_RELAY_TCP_SRV_DOMAIN")]
    tcp_srv_domain: Option<String>,
    /// Public TCP shares on a share edge in the user's own cloud (`on` /
    /// `off`): the computer and its port allocations use the static token.
    #[arg(long, env = "CUA_RELAY_TCP_EDGE", default_value = "off")]
    tcp_edge: String,
    /// Cloudflare zone of the SRV records.
    #[arg(long, env = "CUA_RELAY_DNS_ZONE_ID")]
    dns_zone_id: Option<String>,
    /// Cloudflare API token for the SRV records (DNS Write on that zone).
    #[arg(long, env = "CUA_RELAY_DNS_API_TOKEN", hide_env_values = true)]
    dns_api_token: Option<String>,
    /// Maximum computers per registration token.
    #[arg(long, env = "CUA_RELAY_MAX_MACHINES_PER_TOKEN", default_value_t = 16)]
    max_machines_per_token: usize,
    /// Maximum concurrent client streams per computer.
    #[arg(
        long,
        env = "CUA_RELAY_MAX_STREAMS",
        default_value_t = cua_relay::mux::MAX_STREAMS as u32
    )]
    max_streams_per_machine: u32,
    /// yamux's own per-computer-connection stream cap (S7), of which clients
    /// get at most 15/16; must satisfy machine-window-bytes >= this * 256 KiB.
    #[arg(
        long,
        env = "CUA_RELAY_MACHINE_MAX_STREAMS",
        default_value_t = cua_relay::mux::MAX_STREAMS
    )]
    machine_max_streams: usize,
    /// yamux's per-computer connection receive window in bytes: the most
    /// one computer's connection buffers across all of its streams (S7).
    #[arg(
        long,
        env = "CUA_RELAY_MACHINE_WINDOW_BYTES",
        default_value_t = cua_relay::mux::DEFAULT_WINDOW_BYTES
    )]
    machine_window_bytes: usize,
    /// Largest number of concurrent client streams across every computer at
    /// once (S7): the relay-wide memory budget, enforced with
    /// backpressure. Unset: derived from the container's memory limit
    /// (cgroup), or 4096 without one.
    #[arg(long, env = "CUA_RELAY_MAX_GLOBAL_STREAMS")]
    max_global_streams: Option<u64>,
    /// Seconds without a heartbeat before a computer is dropped.
    #[arg(long, env = "CUA_RELAY_IDLE_SECS", default_value_t = 90)]
    idle_secs: u64,
    /// Forward requests that carry no spacesd credential.
    #[arg(long, env = "CUA_RELAY_ALLOW_ANONYMOUS_CLIENTS")]
    allow_anonymous_clients: bool,
    /// Account mode: OIDC issuer of the account tokens (e.g.
    /// https://auth.cua.ai/realms/<realm>).
    #[arg(long, env = "CUA_RELAY_OIDC_ISSUER")]
    oidc_issuer: Option<String>,
    /// JWKS URL (default: discovered from the issuer).
    #[arg(long, env = "CUA_RELAY_OIDC_JWKS_URL")]
    oidc_jwks_url: Option<String>,
    /// Accepted audiences, comma-separated.
    #[arg(long, env = "CUA_RELAY_OIDC_AUDIENCE", default_value = cua_relay::oidc::DEFAULT_AUDIENCE)]
    oidc_audience: String,
    /// Token claim naming the account (default: sub).
    #[arg(long, env = "CUA_RELAY_ACCOUNT_CLAIM", default_value = "sub")]
    account_claim: String,
    /// Computer directory file (in memory when unset).
    #[arg(long, env = "CUA_RELAY_STATE_FILE")]
    state_file: Option<std::path::PathBuf>,
    /// Ed25519 PKCS#8 assertion signing key, created on first use (a fresh
    /// key per process when unset).
    #[arg(long, env = "CUA_RELAY_SIGNING_KEY_FILE")]
    signing_key_file: Option<std::path::PathBuf>,
    /// Public base URL (assertion issuer and computer URLs).
    #[arg(long, env = "CUA_RELAY_PUBLIC_URL")]
    public_url: Option<String>,
    /// Computer joins admitted per second once the burst is used (a restart
    /// brings every computer back at once; the rest are told to retry
    /// shortly). 0: no limit.
    #[arg(long, env = "CUA_RELAY_JOIN_RATE_PER_SEC", default_value_t = cua_relay::join_limit::DEFAULT_JOIN_RATE_PER_SEC)]
    join_rate_per_sec: f64,
    /// Computer joins admitted at once.
    #[arg(long, env = "CUA_RELAY_JOIN_BURST", default_value_t = cua_relay::join_limit::DEFAULT_JOIN_BURST)]
    join_burst: u32,
    /// Maximum computers per account.
    #[arg(long, env = "CUA_RELAY_MAX_MACHINES_PER_ACCOUNT", default_value_t = 32)]
    max_machines_per_account: usize,
    /// Account mode: require enrolled client devices (`on` / `off`).
    #[arg(long, env = "CUA_RELAY_DEVICE_ENROLLMENT", default_value = "on")]
    device_enrollment: String,
    /// OAuth clients (`azp`) whose account tokens the relay accepts, comma
    /// separated. Unset accepts any client of the issuer, as before. When
    /// phone support is on, set it to the clients meant for this relay (the
    /// CLI, the apps and `cua-spaces-mobile`).
    #[arg(long, env = "CUA_RELAY_OIDC_AUTHORIZED_PARTIES")]
    oidc_authorized_parties: Option<String>,
    /// With `CUA_RELAY_PUSH=on`: whether phones are served (`on`, the default) or
    /// refused (`off`) while the rest of what `CUA_RELAY_PUSH` turns on stays on.
    /// The switch for "no phone, now" that keeps the hardening.
    #[arg(long, env = "CUA_RELAY_PHONES", default_value = "on")]
    phones: String,
    /// With `CUA_RELAY_PUSH=on`: the OAuth client ids whose tokens make a
    /// device a phone (comma separated).
    #[arg(long, env = "CUA_RELAY_PHONE_CLIENTS", default_value = cua_relay::phone::DEFAULT_PHONE_CLIENT)]
    phone_clients: String,
    /// Push notifications for the phone app (`on` / `off`). On needs
    /// account mode. Alerts are sent when an APNs key is set
    /// (`CUA_PUSH_APNS_KEY_FILE`, `CUA_PUSH_APNS_KEY_ID`,
    /// `CUA_PUSH_APNS_TEAM_ID`); without one, phones register and wait.
    #[arg(long, env = "CUA_RELAY_PUSH", default_value = "off")]
    push: String,
    /// Where registered phones and their preferences are kept (default:
    /// next to the state file, `<state>.push.json`; in memory without one).
    #[arg(long, env = "CUA_RELAY_PUSH_FILE")]
    push_file: Option<std::path::PathBuf>,
    /// For a local run without an Apple key: write each alert (no token)
    /// to this JSON-lines file instead of sending it. Never set in production.
    #[arg(long, env = "CUA_PUSH_LOG_FILE")]
    push_log_file: Option<std::path::PathBuf>,
    /// Days a device enrollment lasts without use (each session renews it)
    /// before a fresh sign-in or one approval re-verifies it.
    #[arg(long, env = "CUA_RELAY_DEVICE_TTL_DAYS", default_value_t = 30)]
    device_ttl_days: u64,
    /// Days after the first start with device enrollment during which
    /// unenrolled devices keep access (flagged and audited). Safe default:
    /// 0 (ended). Set this only for a time-boxed rollout window; a stolen
    /// account token alone reaches every computer while it is open (S3).
    #[arg(long, env = "CUA_RELAY_DEVICE_GRACE_DAYS", default_value_t = 0)]
    device_grace_days: u64,
    /// Maximum age of the sign-in (`auth_time`) that enrolls a device
    /// without an approval.
    #[arg(
        long,
        env = "CUA_RELAY_DEVICE_BOOTSTRAP_MAX_AUTH_AGE_SECS",
        default_value_t = 600
    )]
    device_bootstrap_max_auth_age_secs: u64,
    /// Strict enrollment: a fresh sign-in enrolls only an account's first
    /// device, a re-key of a computer it already has, or (verified email) a
    /// sign-in proving MFA; any other new device needs an approval from an
    /// enrolled device. Off by default: a fresh sign-in enrolls any device
    /// of the account. `phones` applies the strict rule only to phone-class
    /// devices (enrolled by a `CUA_RELAY_PHONE_CLIENTS` client or reporting
    /// a phone platform); every other device keeps the default. It needs
    /// `CUA_RELAY_PUSH=on` and a non-empty `CUA_RELAY_PHONE_CLIENTS`.
    #[arg(
        long,
        env = "CUA_RELAY_DEVICE_REQUIRE_APPROVAL",
        num_args = 0..=1,
        default_missing_value = "true",
        default_value = "false"
    )]
    device_require_approval: String,
    /// Devices and audit log file (default: `<state file>.devices.json`).
    #[arg(long, env = "CUA_RELAY_DEVICES_FILE")]
    devices_file: Option<std::path::PathBuf>,
    /// Seconds to let open requests finish after SIGTERM / SIGINT before
    /// exiting (computers and clients reconnect on their own).
    #[arg(long, env = "CUA_RELAY_SHUTDOWN_GRACE_SECS", default_value_t = 10)]
    shutdown_grace_secs: u64,
    /// Seconds after SIGTERM to keep machine tunnels open for client
    /// streams still running (connection draining), refusing new tunnels
    /// meanwhile; then the tunnels close cleanly and the relay exits. The
    /// hard stop is this plus the shutdown grace. 0: close at once.
    #[arg(long, env = "CUA_RELAY_DRAIN_SECS", default_value_t = 0)]
    drain_secs: u64,
    /// The mesh coordinator and encrypted relay (`on` / `off`). Off unless
    /// set: a relay serves the mesh only when its deployment opts in.
    #[arg(long, env = "CUA_RELAY_MESH", default_value = "off")]
    mesh: String,
    /// Relay mesh packets between peers whose direct path fails (`on` /
    /// `off`; the relay only ever forwards ciphertext).
    #[arg(long, env = "CUA_RELAY_MESH_RELAY", default_value = "on")]
    mesh_relay: String,
    /// Hard cap in bytes on all traffic this relay forwards per UTC calendar
    /// month, mesh packets and computer tunnels together (`0`: unlimited).
    /// Once reached, relayed traffic is refused until the next month; direct
    /// connections, their discovery and STUN go on. Counted per relay
    /// instance. Needs a file to keep the count in (see
    /// `--egress-file`).
    #[arg(long, env = "CUA_RELAY_MONTHLY_CAP_BYTES", default_value_t = 0)]
    monthly_cap_bytes: u64,
    /// Where this month's traffic count persists (default:
    /// `<state>.egress.json`).
    #[arg(long, env = "CUA_RELAY_EGRESS_FILE")]
    egress_file: Option<std::path::PathBuf>,
    /// UDP address to answer STUN on (e.g. `0.0.0.0:3478`), so mesh nodes
    /// learn their public address.
    #[arg(long, env = "CUA_RELAY_MESH_STUN_LISTEN")]
    mesh_stun_listen: Option<std::net::SocketAddr>,
    /// STUN servers to advertise (`host:port`, comma-separated). Default:
    /// this relay's public host on the `--mesh-stun-listen` port.
    #[arg(long, env = "CUA_RELAY_MESH_STUN")]
    mesh_stun: Option<String>,
    /// Where the mesh registry persists (default: `<state>.mesh.json`).
    #[arg(long, env = "CUA_RELAY_MESH_FILE")]
    mesh_file: Option<std::path::PathBuf>,
    /// Pool writes leave at least this percent of the state volume free
    /// (device, session and directory writes may use it).
    #[arg(long, env = "CUA_RELAY_STATE_RESERVE_PERCENT", default_value_t = 15)]
    state_reserve_percent: u64,
    /// ... and at least this many MiB.
    #[arg(long, env = "CUA_RELAY_STATE_RESERVE_MIB", default_value_t = 256)]
    state_reserve_mib: u64,
    /// Most MiB one account's pool keeps on the state volume.
    #[arg(long, env = "CUA_RELAY_POOL_ACCOUNT_QUOTA_MIB", default_value_t = 512)]
    pool_account_quota_mib: u64,
    /// Probe address answering `GET /healthz` from the moment the relay
    /// starts, standby included (e.g. `0.0.0.0:8081`). See
    /// `cua_relay::handover`.
    #[arg(long, env = "CUA_RELAY_HEALTH_LISTEN")]
    health_listen: Option<SocketAddr>,
    /// Seconds after start during which a request for a known computer that
    /// is not connected yet waits for it to reconnect instead of failing.
    #[arg(long, env = "CUA_RELAY_RECONNECT_GRACE_SECS", default_value_t = 15)]
    reconnect_grace_secs: u64,
    /// OIDC client id of the browser sign-in for `cua share` links (a
    /// public client with PKCE; its redirect URI is
    /// `<public url>/v1/web/callback`). Needs `--public-url`,
    /// `--host-domain` and account mode. Unset: no browser sign-in.
    #[arg(long, env = "CUA_RELAY_WEB_CLIENT_ID")]
    web_client_id: Option<String>,
    /// Client secret of a confidential browser sign-in client.
    #[arg(long, env = "CUA_RELAY_WEB_CLIENT_SECRET", hide_env_values = true)]
    web_client_secret: Option<String>,
    /// Sustained requests per second one address may send to public share
    /// links.
    #[arg(
        long,
        env = "CUA_RELAY_SHARE_PUBLIC_RPS_PER_IP",
        default_value_t = 20.0
    )]
    share_public_rps_per_ip: f64,
    /// Burst of requests one address may send to public share links.
    #[arg(
        long,
        env = "CUA_RELAY_SHARE_PUBLIC_BURST_PER_IP",
        default_value_t = 60.0
    )]
    share_public_burst_per_ip: f64,
    /// Sustained requests per second one machine's public share links take
    /// from everyone together.
    #[arg(
        long,
        env = "CUA_RELAY_SHARE_PUBLIC_RPS_PER_MACHINE",
        default_value_t = 200.0
    )]
    share_public_rps_per_machine: f64,
    /// Burst of requests one machine's public share links take.
    #[arg(
        long,
        env = "CUA_RELAY_SHARE_PUBLIC_BURST_PER_MACHINE",
        default_value_t = 600.0
    )]
    share_public_burst_per_machine: f64,
    /// File holding the 32-byte key behind analytics ids, log tags and the
    /// names of static tokens in the mesh registry; created 0600 on first
    /// use. Default: `<state file>.analytics-key`, else next to the devices
    /// or mesh file.
    #[arg(long, env = "CUA_RELAY_ANALYTICS_KEY_FILE")]
    analytics_key_file: Option<std::path::PathBuf>,
    /// Days audit log entries are kept (0: only the per-account count limit).
    #[arg(
        long,
        env = "CUA_RELAY_AUDIT_RETENTION_DAYS",
        default_value_t = cua_relay::server::DEFAULT_AUDIT_RETENTION_DAYS
    )]
    audit_retention_days: u64,
    /// Days a mesh node may be offline before its stored endpoints are
    /// dropped (its key registration stays; 0: never).
    #[arg(
        long,
        env = "CUA_RELAY_MESH_ENDPOINT_RETENTION_DAYS",
        default_value_t = cua_relay::server::DEFAULT_MESH_ENDPOINT_RETENTION_DAYS
    )]
    mesh_endpoint_retention_days: u64,
    /// Reverse proxies (comma-separated CIDRs) whose `X-Forwarded-For` the
    /// relay believes, e.g. the ingress pod network. Empty: the header is
    /// ignored and the connecting address is the client.
    #[arg(long, env = "CUA_RELAY_TRUSTED_PROXIES", default_value = "")]
    trusted_proxies: String,
    /// Exact browser origins allowed to call the relay cross-origin
    /// (comma-separated, e.g. `https://live.cua.ai`). Wildcards (`*`) are
    /// rejected and `Access-Control-Allow-Credentials` is never emitted.
    /// Empty: no CORS headers are added.
    #[arg(long, env = "CUA_RELAY_CORS_ORIGINS", default_value = "")]
    cors_origins: String,
    /// Serve only STUN on `--mesh-stun-listen` (and `/healthz` on
    /// `--listen`): a separate process owns the STUN host port, so relay
    /// pods can overlap during a deploy.
    #[arg(long, env = "CUA_RELAY_STUN_ONLY")]
    stun_only: bool,
    /// Optional hosted-relay features: plan metering, Teams and the Spaces
    /// API.
    #[cfg(feature = "hosted")]
    #[command(flatten)]
    hosted: cua_relay::hosted::HostedArgs,
}

fn on_off(name: &str, value: &str) -> Result<bool, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "1" | "yes" => Ok(true),
        "off" | "false" | "0" | "no" => Ok(false),
        other => Err(format!("{name}={other:?}: use on or off")),
    }
}

/// Resolves on SIGINT or, on Unix, SIGTERM: the stop signal Kubernetes and
/// Docker send. Without a SIGTERM handler the relay, as PID 1 in a
/// container, ignores it and is only killed after the grace period.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
                return;
            }
            Err(e) => tracing::warn!(%e, "cannot handle SIGTERM"),
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // Fixes the boot identity (`x-cua-relay-boot`) at process start.
    let _ = cua_relay::route_marker::boot();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    #[cfg(all(unix, feature = "jemalloc"))]
    cua_relay::process_memory::use_jemalloc();
    let args = Args::parse();
    if args.stun_only {
        let addr = args
            .mesh_stun_listen
            .ok_or("CUA_RELAY_STUN_ONLY needs CUA_RELAY_MESH_STUN_LISTEN")?;
        let sock = tokio::net::UdpSocket::bind(addr).await?;
        let listener = tokio::net::TcpListener::bind(args.listen).await?;
        tracing::info!(%addr, health = %args.listen, "STUN only");
        tokio::select! {
            _ = cua_relay::mesh::serve_stun(sock) => {}
            served = cua_relay::handover::serve_health(listener) => served?,
            _ = shutdown_signal() => tracing::info!("shutting down"),
        }
        return Ok(());
    }
    // Ports first: from here on connections queue (the listen backlog)
    // instead of being refused, while this relay waits its turn below.
    let listener = tokio::net::TcpListener::bind(args.listen).await?;
    if let Some(addr) = args.health_listen {
        let health = tokio::net::TcpListener::bind(addr).await?;
        tracing::info!(%addr, "health probe listening");
        tokio::spawn(async move {
            if let Err(e) = cua_relay::handover::serve_health(health).await {
                tracing::error!(%e, "health probe stopped");
            }
        });
    }
    let mut tokens: Vec<String> = args
        .tokens
        .iter()
        .flat_map(|t| t.split(','))
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty())
        .collect();
    if let Some(file) = &args.token_file {
        tokens.extend(
            std::fs::read_to_string(file)?
                .lines()
                .map(|l| l.trim().to_owned())
                .filter(|l| !l.is_empty() && !l.starts_with('#')),
        );
    }
    let oidc = args.oidc_issuer.as_ref().map(|issuer| {
        let mut config = cua_relay::oidc::OidcConfig::new(issuer.clone());
        config.jwks_url = args.oidc_jwks_url.clone();
        config.audiences = args
            .oidc_audience
            .split(',')
            .map(|a| a.trim().to_owned())
            .filter(|a| !a.is_empty())
            .collect();
        config.account_claim = args.account_claim.clone();
        // With phone support on, a token that is not valid yet is refused.
        config.validate_nbf = on_off("CUA_RELAY_PUSH", &args.push).unwrap_or(false);
        config.authorized_parties = args
            .oidc_authorized_parties
            .as_deref()
            .unwrap_or("")
            .split(',')
            .map(|a| a.trim().to_owned())
            .filter(|a| !a.is_empty())
            .collect();
        let validator = std::sync::Arc::new(cua_relay::oidc::OidcValidator::new(config));
        validator.spawn_refresher();
        validator
    });
    let share_web = match args.web_client_id.clone().filter(|c| !c.is_empty()) {
        Some(client_id) => {
            if oidc.is_none() || args.public_url.is_none() || args.host_domain.is_none() {
                return Err("CUA_RELAY_WEB_CLIENT_ID needs CUA_RELAY_OIDC_ISSUER, CUA_RELAY_PUBLIC_URL and CUA_RELAY_HOST_DOMAIN (share links sign in on the relay's origin and open on their own)".into());
            }
            Some(cua_relay::share_web::ShareWebConfig {
                client_id,
                client_secret: args.web_client_secret.clone().filter(|s| !s.is_empty()),
            })
        }
        None => None,
    };
    if tokens.is_empty() && oidc.is_none() {
        return Err("no way to register computers: set CUA_RELAY_TOKENS / --token-file (static) or CUA_RELAY_OIDC_ISSUER (accounts)".into());
    }
    let device_enrollment = match args.device_enrollment.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "1" | "yes" => true,
        "off" | "false" | "0" | "no" => false,
        other => {
            return Err(format!("CUA_RELAY_DEVICE_ENROLLMENT={other:?}: use on or off").into())
        }
    };
    if !device_enrollment && oidc.is_some() {
        tracing::warn!("device enrollment is off: an account token alone reaches machines");
    }
    let mesh_enabled = on_off("CUA_RELAY_MESH", &args.mesh)?;
    let mut mesh_stun: Vec<String> = args
        .mesh_stun
        .as_deref()
        .unwrap_or("")
        .split(',')
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    if mesh_stun.is_empty() {
        if let (Some(listen), Some(public)) = (args.mesh_stun_listen, args.public_url.as_deref()) {
            if let Some(host) = url::Url::parse(public)
                .ok()
                .and_then(|u| u.host_str().map(str::to_owned))
            {
                mesh_stun.push(format!("{host}:{}", listen.port()));
            }
        }
    }
    let cors_origins = cua_relay::server::CorsOrigins::parse(&args.cors_origins)
        .map_err(|e| format!("CUA_RELAY_CORS_ORIGINS: {e}"))?;
    #[cfg(feature = "hosted")]
    let (meter, org_access) = args
        .hosted
        .configs(oidc.is_some(), args.oidc_issuer.as_deref())?;
    cua_relay::egress::preflight(
        cua_relay::egress::count_file(args.egress_file.as_deref(), args.state_file.as_deref())
            .as_deref(),
        args.monthly_cap_bytes,
    )?;
    // One relay per state directory (CUA-1774): wait here, in standby, until
    // the relay before this one exits. Every config error above surfaces
    // before this point, so a bad deploy never takes over.
    // The traffic count's directory is locked too when it is another one: two
    // relays on one count would each overwrite what the other forwarded.
    let state_dirs: Vec<_> = [
        args.state_file.as_ref().or(args.devices_file.as_ref()),
        args.egress_file.as_ref(),
    ]
    .into_iter()
    .flatten()
    .map(|p| cua_relay::handover::dir_of(p))
    .collect();
    let _state_locks = cua_relay::handover::StateLock::acquire_all(&state_dirs).await?;
    let signing_key = match &args.signing_key_file {
        Some(path) => Some(std::sync::Arc::new(
            cua_relay::assertion::RelayKey::load_or_create(path)?,
        )),
        None => None,
    };
    let tcp_shares = match args.tcp_ports.as_deref().filter(|p| !p.trim().is_empty()) {
        None => None,
        Some(ports) => {
            let ports = cua_relay::tcp_shares::TcpShareConfig::parse_ports(ports)
                .map_err(|e| format!("CUA_RELAY_TCP_PORTS={e}"))?;
            let public_host = args
                .tcp_host
                .clone()
                .filter(|h| !h.trim().is_empty())
                .ok_or(
                    "CUA_RELAY_TCP_PORTS needs CUA_RELAY_TCP_HOST (the host people connect to)",
                )?;
            let dns = match (
                args.dns_zone_id.clone().filter(|v| !v.is_empty()),
                args.dns_api_token.clone().filter(|v| !v.is_empty()),
            ) {
                (Some(zone_id), Some(token)) => Some(cua_relay::tcp_shares::DnsConfig {
                    zone_id,
                    token,
                    api_base: "https://api.cloudflare.com/client/v4".into(),
                }),
                (None, None) => None,
                _ => {
                    return Err(
                        "CUA_RELAY_DNS_ZONE_ID and CUA_RELAY_DNS_API_TOKEN go together".into(),
                    )
                }
            };
            let edge = on_off("CUA_RELAY_TCP_EDGE", &args.tcp_edge)?;
            let proxy_protocol = on_off("CUA_RELAY_TCP_PROXY_PROTOCOL", &args.tcp_proxy_protocol)?;
            // A share edge takes players directly: a client address comes
            // only from its own listener, never from a header a client sends.
            if edge && proxy_protocol {
                return Err("CUA_RELAY_TCP_EDGE takes connections directly: turn CUA_RELAY_TCP_PROXY_PROTOCOL off".into());
            }
            Some(cua_relay::tcp_shares::TcpShareConfig {
                ports,
                listen: args.tcp_listen,
                public_host,
                proxy_protocol,
                per_account: args.tcp_per_account.max(1),
                per_machine: args.tcp_per_machine.max(1),
                conn_rps_per_ip: args.tcp_conn_rps_per_ip.max(0.01),
                conn_burst_per_ip: args.tcp_conn_burst_per_ip.max(1.0),
                max_conns_per_share: args.tcp_max_conns.max(1),
                bytes_per_sec: args.tcp_bytes_per_sec.max(1024),
                max_ttl: Duration::from_secs(args.tcp_max_ttl_hours.clamp(1, 24) * 3600),
                srv_domain: args.tcp_srv_domain.clone().filter(|d| !d.trim().is_empty()),
                dns,
                edge,
                ..cua_relay::tcp_shares::TcpShareConfig::default()
            })
        }
    };
    let push = if on_off("CUA_RELAY_PUSH", &args.push)? {
        if oidc.is_none() {
            return Err("CUA_RELAY_PUSH=on needs account mode (CUA_RELAY_OIDC_ISSUER)".into());
        }
        // A public relay with phone support starts only with the two settings that make it safe:
        // the clients allowed to sign in (a token for any other client of the issuer is refused) and
        // where the ingress is (every rate limit keys on the caller's address: without it they see
        // the proxy's own).
        cua_relay::phone::check_secure_config(
            args.public_url.as_deref(),
            args.oidc_authorized_parties.as_deref().unwrap_or(""),
            &args.trusted_proxies,
        )?;
        let registry = match args.push_file.clone().or_else(|| {
            args.state_file
                .as_ref()
                .map(|p| p.with_extension("push.json"))
        }) {
            Some(path) => cua_push::Registry::open(path)?,
            None => cua_push::Registry::in_memory(),
        };
        let provider: std::sync::Arc<dyn cua_push::PushProvider> = match (
            args.push_log_file.clone(),
            cua_push::apns::ApnsConfig::from_env()?,
        ) {
            (Some(path), _) => {
                tracing::warn!(file = %path.display(), "push alerts are written to a file, not sent");
                std::sync::Arc::new(cua_push::provider::LogProvider::new(path))
            }
            (None, Some(cfg)) => {
                tracing::info!(topic = %cfg.topic, "push: APNs");
                std::sync::Arc::new(cua_push::apns::ApnsProvider::new(cfg)?)
            }
            (None, None) => {
                tracing::warn!("push is on but no APNs key is set (CUA_PUSH_APNS_KEY_FILE): phones register, alerts wait");
                std::sync::Arc::new(cua_push::NoProvider)
            }
        };
        let clients: Vec<String> = args
            .phone_clients
            .split(',')
            .map(|c| c.trim().to_owned())
            .filter(|c| !c.is_empty())
            .collect();
        Some(
            cua_relay::push_api::PushConfig::new(std::sync::Arc::new(cua_push::PushHub::new(
                registry, provider,
            )))
            .with_phone_clients(clients)
            .with_phones(on_off("CUA_RELAY_PHONES", &args.phones)?),
        )
    } else {
        None
    };
    let (require_approval, approval_phones_only) =
        cua_relay::devices::DevicePolicy::parse_approval(&args.device_require_approval)?;
    cua_relay::devices::DevicePolicy::check_approval_scope(
        approval_phones_only,
        push.as_ref().map(|p| p.phone_clients()),
    )?;
    let memory_limit = cua_relay::process_memory::cgroup_memory_limit();
    let max_global_streams =
        cua_relay::process_memory::resolve_stream_budget(args.max_global_streams, memory_limit);
    tracing::info!(
        max_global_streams,
        memory_limit_mib = memory_limit.map(|b| b >> 20),
        explicit = args.max_global_streams.is_some(),
        "client stream budget"
    );
    let config = RelayConfig {
        tcp_shares,
        push,
        tokens,
        max_machines_per_token: args.max_machines_per_token,
        join_rate_per_sec: args.join_rate_per_sec,
        join_burst: args.join_burst,
        max_streams_per_machine: args.max_streams_per_machine,
        max_global_streams,
        client_keepalive: RelayConfig::default().client_keepalive,
        machine_max_streams: args.machine_max_streams,
        machine_window_bytes: args.machine_window_bytes,
        machine_idle_timeout: Duration::from_secs(args.idle_secs.max(5)),
        keep_path_mode: on_off("CUA_RELAY_KEEP_PATH_MODE", &args.keep_path_mode)?,
        host_domain: args.host_domain,
        admin_token: args.admin_token.filter(|t| !t.is_empty()),
        require_client_credentials: !args.allow_anonymous_clients,
        oidc,
        state_file: args.state_file,
        signing_key,
        public_url: args.public_url,
        max_machines_per_account: args.max_machines_per_account,
        device_enrollment,
        device_policy: cua_relay::devices::DevicePolicy {
            ttl_secs: args.device_ttl_days.max(1) * 86_400,
            grace_secs: args.device_grace_days * 86_400,
            bootstrap_max_auth_age_secs: args.device_bootstrap_max_auth_age_secs,
            require_approval,
            approval_phones_only,
            ..cua_relay::devices::DevicePolicy::default()
        },
        devices_file: args.devices_file,
        mesh: cua_relay::mesh::MeshConfig {
            enabled: mesh_enabled,
            relay: on_off("CUA_RELAY_MESH_RELAY", &args.mesh_relay)?,
            stun: mesh_stun,
        },
        mesh_file: args.mesh_file,
        monthly_cap_bytes: args.monthly_cap_bytes,
        egress_file: args.egress_file,
        egress_clock: cua_relay::clock::Clock::default(),
        storage_limits: cua_relay::storage::StorageLimits {
            reserve_percent: args.state_reserve_percent.min(90),
            reserve_min_bytes: args.state_reserve_mib << 20,
            pool_account_quota_bytes: args.pool_account_quota_mib.max(1) << 20,
        },
        #[cfg(feature = "hosted")]
        meter,
        #[cfg(feature = "hosted")]
        org_access,
        drain: Duration::from_secs(args.drain_secs),
        reconnect_grace: Duration::from_secs(args.reconnect_grace_secs),
        share_web,
        analytics_key_file: args.analytics_key_file,
        audit_retention_days: args.audit_retention_days,
        mesh_endpoint_retention_days: args.mesh_endpoint_retention_days,
        trusted_proxies: cua_relay::proxies::TrustedProxies::parse(
            cua_relay::phone::proxies_setting(&args.trusted_proxies),
        )
        .map_err(|e| format!("--trusted-proxies: {e}"))?,
        cors_origins,
        share_limits: cua_relay::share_web::ShareLimits {
            per_ip_rps: args.share_public_rps_per_ip.max(0.1),
            per_ip_burst: args.share_public_burst_per_ip.max(1.0),
            per_machine_rps: args.share_public_rps_per_machine.max(0.1),
            per_machine_burst: args.share_public_burst_per_machine.max(1.0),
        },
    };
    match (config.monthly_cap_bytes, config.egress_path()) {
        (0, _) => tracing::info!(
            "relayed traffic is not capped (set CUA_RELAY_MONTHLY_CAP_BYTES to bound it)"
        ),
        (cap_bytes, file) => tracing::info!(
            cap_bytes,
            file = file.map(|p| p.display().to_string()),
            "relayed traffic is capped per UTC month, for this relay instance alone"
        ),
    }
    let relay = Relay::try_new(config)?;
    if mesh_enabled {
        if let Some(addr) = args.mesh_stun_listen {
            let sock = tokio::net::UdpSocket::bind(addr).await?;
            tracing::info!(%addr, "mesh STUN listening");
            tokio::spawn(cua_relay::mesh::serve_stun(sock));
        }
    }
    tracing::info!(listen = %args.listen, "cua-relay listening");
    let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
    let serve = relay.serve(listener, async move {
        shutdown_signal().await;
        tracing::info!("shutting down");
        let _ = stop_tx.send(true);
    });
    // Long-lived streams (gRPC, tunnels) would hold a graceful shutdown
    // open indefinitely: bound it.
    // The drain runs inside the shutdown, so the hard stop leaves it its time
    // first; the grace then covers the requests still open after it.
    let grace = Duration::from_secs(args.shutdown_grace_secs.saturating_add(args.drain_secs));
    tokio::select! {
        served = serve => served?,
        _ = async {
            let _ = stop_rx.wait_for(|stopped| *stopped).await;
            tokio::time::sleep(grace).await;
        } => tracing::info!(?grace, "shutdown grace elapsed with open connections; exiting"),
    }
    Ok(())
}
