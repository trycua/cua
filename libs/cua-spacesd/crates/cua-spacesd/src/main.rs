// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua-spacesd`: the in-sandbox daemon. One port (default 3211) serves
//! the `cua.env.v1` contract over native gRPC and gRPC-Web plus the HTTP side
//! channels; `join` additionally exposes it through a `cua-relay`.

#[cfg(not(cua_headless))]
mod doctor;
#[cfg(all(target_os = "macos", not(cua_headless)))]
// The app reads the driver's status, settings and permissions from the
// driver's own socket; only `spawn` and the supervisor run here.
#[allow(dead_code)]
mod embedded_driver;
#[cfg(not(cua_headless))]
mod legacy;
mod phone;
#[cfg(target_os = "linux")]
mod volume_mount;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use clap::{Args, Parser, Subcommand};
use cua_spacesd_server::config::{self, ServerConfig};
use cua_spacesd_server::{secrets, ServerBuilder, ServerContext};

/// cua-spacesd: the daemon inside every cua sandbox.
// No `Debug` here or on what it holds: the arguments include tokens.
#[derive(Parser)]
#[command(
    name = "cua-spacesd",
    version,
    about,
    args_conflicts_with_subcommands = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    #[command(flatten)]
    serve: ServeArgs,
}

// Parsed once at startup: the size of the largest variant does not matter
// (on Windows `JoinArgs` is far larger than the rest).
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
enum Command {
    /// Serve on the local port (the default).
    Serve(ServeArgs),
    /// Serve locally and publish through a cua-relay (for computers behind NAT).
    Join(JoinArgs),
    /// Privileged helper for --await-token-file: mirror a root-only token
    /// file (the Fleet claim Secret) to a file the driver's user can read.
    #[cfg(unix)]
    TokenSync(TokenSyncArgs),
    /// Mount Cua Volume for the driver's VolumeService (Linux; run as root
    /// by the driver through `sudo -n`).
    #[cfg(target_os = "linux")]
    #[command(hide = true)]
    VolumeMount(volume_mount::VolumeMountArgs),
    /// Bind a folder of the mounted Cua Volume at another path, or undo one
    /// (Linux; run as root by the driver, through `sudo -n` if need be).
    #[cfg(target_os = "linux")]
    #[command(hide = true)]
    VolumeBind(volume_mount::VolumeBindArgs),
    /// The root service that mounts Cua Volume for the driver (Linux; run
    /// by the image's init as root).
    #[cfg(target_os = "linux")]
    #[command(hide = true)]
    VolumeHelper(volume_mount::VolumeHelperArgs),
    /// Apply `Init{new_machine}` to the guest as root (entropy credit and
    /// CRNG reseed, clock, /etc/machine-id): reads the request as JSON on
    /// stdin, prints the report (Linux; run by the driver through
    /// `sudo -n`).
    #[cfg(target_os = "linux")]
    #[command(hide = true)]
    NewMachine,
    /// PID 1 of an OCI image that has no cua-spacesd (Cua injects this
    /// binary into it): runs the image's command as a supervised child
    /// with the image's user and working directory, serves cua-spacesd
    /// beside it, reaps zombies and forwards signals. Unix only.
    #[cfg(unix)]
    Supervise(SuperviseArgs),
    /// The file helper behind `FilesystemService` `run_as`: drops to
    /// `--user`, then serves the file service on the socket it was started
    /// with (stdin). Started by the driver as root or through `sudo -n`.
    #[cfg(unix)]
    #[command(hide = true)]
    FsAs(FsAsArgs),
    /// Check this guest against its image's claims and print one report
    /// (exit 0 pass, 1 fail, 2 the doctor itself failed).
    #[cfg(not(cua_headless))]
    Doctor(doctor::DoctorArgs),
    /// The machine owner's side of phones: the kill switch (`off`, `on`) and
    /// the log of what phones did.
    Phone(phone::PhoneArgs),
    /// Print what this binary was built with (version, protocol revision,
    /// linked cua-driver, tool schema hash, compiled encoders) as JSON. Image
    /// builds record it in /etc/cua-image/manifest.json.
    BuildInfo,
    /// This process's own live Screen Recording and Accessibility TCC
    /// status (macOS only), as JSON: `{"accessibility":bool,
    /// "screen_recording":bool}`. Those grants are per executable, so only
    /// cua-spacesd can answer for itself; `cua host setup` and `cua
    /// doctor` call this instead of guessing from another process.
    /// Nothing here grants or opens anything.
    #[cfg(target_os = "macos")]
    #[command(hide = true)]
    CheckPermissions,
    /// Pre-consolidation daemon modes (Unix socket, QUIC, remote shares).
    #[cfg(not(cua_headless))]
    #[command(disable_help_flag = true)]
    Legacy {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

#[derive(Args, Clone)]
struct ServeArgs {
    /// Listen address. Default: 0.0.0.0:<port> with a token, 127.0.0.1:<port> without.
    #[arg(long, env = "CUA_ENV_LISTEN")]
    listen: Option<SocketAddr>,
    /// Port used when --listen is not given.
    #[arg(long, env = "CUA_ENV_PORT", default_value_t = cua_proto::SPACESD_DEFAULT_PORT)]
    port: u16,
    /// Access token (prefer CUA_ENV_TOKEN or the token file).
    #[arg(long, hide_env_values = true)]
    token: Option<String>,
    /// Token file.
    #[arg(long, env = "CUA_ENV_TOKEN_FILE", default_value = config::DEFAULT_TOKEN_FILE)]
    token_file: PathBuf,
    /// Allow a non-loopback bind without a token: only GetCapabilities,
    /// Health and Init answer until Init installs one (first-claim bootstrap
    /// behind an authenticated gateway).
    #[arg(
        long,
        env = "CUA_ENV_INSECURE_BOOTSTRAP",
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    insecure_bootstrap: bool,
    /// Take the token only from --token-file, watching it: bind even while
    /// it is empty (serving only GetCapabilities and Health), install or
    /// rotate when it changes, revoke when it is emptied or removed. Tokens
    /// are never accepted over the network in this mode.
    #[arg(
        long,
        env = "CUA_ENV_AWAIT_TOKEN_FILE",
        value_parser = clap::builder::BoolishValueParser::new(),
        conflicts_with_all = ["token", "insecure_bootstrap"]
    )]
    await_token_file: bool,
    /// Token file poll interval in milliseconds (--await-token-file).
    #[arg(
        long,
        env = "CUA_ENV_TOKEN_POLL_MS",
        default_value_t = 500,
        hide = true
    )]
    token_poll_ms: u64,
    /// State directory (upload staging, CA bundle, teleport staging).
    #[arg(long, env = "CUA_ENV_DATA_DIR")]
    data_dir: Option<PathBuf>,
    /// Report this runtime instead of detecting it.
    #[arg(long, env = "CUA_ENV_RUNTIME")]
    runtime: Option<String>,
    /// Allow Shutdown(GUEST_POWEROFF / GUEST_REBOOT).
    #[arg(long, env = "CUA_ENV_ALLOW_GUEST_POWER")]
    allow_guest_power: bool,
    /// Presence cursor-shape probe: `false` never moves the idle guest
    /// pointer to read a participant's real cursor shape (presence then uses
    /// the accessibility hit-test only). `SystemService.Init` can change it.
    #[arg(long, env = "CUA_SPACESD_CURSOR_PROBE", default_value_t = true, action = clap::ArgAction::Set, value_parser = clap::builder::BoolishValueParser::new())]
    cursor_probe: bool,
    /// Do not serve /mcp.
    #[arg(long, env = "CUA_ENV_NO_MCP")]
    no_mcp: bool,
    /// Do not record remote accesses in `<data-dir>/access.log`.
    #[arg(long, env = "CUA_SPACESD_NO_ACCESS_LOG")]
    no_access_log: bool,
    /// Do not link the cua-driver tool registry (Driver service and /mcp
    /// report unsupported). Remote callers only: the Cua Driver this Mac's
    /// coding agents use (`embedded_driver`) runs either way.
    #[arg(long, env = "CUA_ENV_NO_DRIVER")]
    no_driver: bool,
    /// Do not serve the desktop services (Computer, Windows, Accessibility,
    /// Stream, Presence, /media). The embedded Cua Driver for this Mac's
    /// coding agents still runs.
    #[arg(long, env = "CUA_ENV_NO_DESKTOP")]
    no_desktop: bool,
    /// Teleport destination (default ~/Downloads).
    #[arg(long, env = "CUA_ENV_DOWNLOADS_DIR")]
    downloads_dir: Option<PathBuf>,
    /// Always use the polling filesystem watcher.
    #[arg(long, env = "CUA_ENV_POLL_WATCHER")]
    poll_watcher: bool,
    /// UDP port of the direct QUIC media listener, bound on the --listen
    /// address (0 = no QUIC; media stays on the /media WebSocket).
    #[arg(long, env = "CUA_ENV_QUIC_PORT", default_value_t = cua_proto::SPACESD_DEFAULT_QUIC_PORT)]
    quic_port: u16,
    /// Mesh UDP port that reaches the QUIC media listener over the mesh
    /// (`join`, when the relay coordinates a mesh). Peers dial the same
    /// number, so leave it at the default unless every peer is told too.
    /// A port of the mesh's own network, not of the operating system, so
    /// two hosts on one machine do not compete for it.
    #[arg(long, env = "CUA_ENV_MESH_UDP_PORT", default_value_t = config::DEFAULT_MESH_UDP_PORT)]
    mesh_udp_port: u16,
    /// Default per-process scrollback in bytes.
    #[arg(long, env = "CUA_ENV_SCROLLBACK_BYTES", default_value_t = config::DEFAULT_SCROLLBACK_BYTES)]
    scrollback_bytes: u64,
    /// Serve `HostSpacesService` on this listener from this host policy
    /// (written by `cua host setup --direct ... --provide-spaces`, reloaded
    /// on every call): the token holder creates Spaces on this computer,
    /// from loopback, Tailscale and private LAN addresses unless the
    /// policy allows any address.
    #[arg(long, env = "CUA_ENV_DIRECT_HOST_POLICY")]
    direct_host_policy: Option<PathBuf>,
    /// Identify callers on your tailnet (Tailscale or Headscale) by their
    /// tailnet login, per this host policy's owner and share lists (`cua
    /// host setup --tailnet` writes it). Others still use the env token.
    #[arg(long, env = "CUA_TAILNET_IDENTITY_POLICY")]
    tailnet_identity_policy: Option<PathBuf>,
    /// Print the effective configuration as JSON (never the token) and exit.
    #[arg(long)]
    print_config: bool,
}

/// What `supervise` does when the image's command exits by itself.
#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum SuperviseExit {
    /// The Space ends with the command's exit status.
    Exit,
    /// The Space keeps serving (an image's default `CMD` such as `/bin/sh`
    /// exits at once without a terminal).
    Serve,
}

#[cfg(unix)]
#[derive(Args, Debug, Clone)]
struct SuperviseArgs {
    /// The image's `User` (`name`, `uid`, `name:group`, `uid:gid`), looked up
    /// in the image's /etc/passwd and /etc/group. Default: the current user.
    #[arg(long)]
    user: Option<String>,
    /// The image's working directory.
    #[arg(long)]
    workdir: Option<PathBuf>,
    /// What an exit of the command by itself means.
    #[arg(long, value_enum, default_value_t = SuperviseExit::Exit)]
    on_exit: SuperviseExit,
    /// Variables the command must not see (the Space's secrets).
    #[arg(
        long,
        value_delimiter = ',',
        default_values_t = secrets::ENV_VARS.map(String::from)
    )]
    hide_env: Vec<String>,
    /// The image's ENTRYPOINT and CMD. Empty serves cua-spacesd alone.
    #[arg(last = true)]
    command: Vec<String>,
}

#[cfg(unix)]
fn supervise(args: SuperviseArgs) -> i32 {
    use cua_spacesd_supervise as sup;
    let program = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("cua-spacesd supervise: cannot find itself: {e}");
            return 1;
        }
    };
    sup::run(sup::Config {
        workload: (!args.command.is_empty()).then_some(sup::Workload {
            argv: args.command,
            user: args.user,
            workdir: args.workdir,
            env_remove: args.hide_env,
        }),
        server: Some(sup::Server {
            program,
            args: vec!["serve".into()],
            // A guest image without a desktop: core services only.
            env_defaults: vec![
                ("CUA_ENV_NO_DESKTOP".into(), "true".into()),
                ("CUA_ENV_NO_DRIVER".into(), "true".into()),
                ("CUA_ENV_QUIC_PORT".into(), "0".into()),
            ],
        }),
        on_exit: match args.on_exit {
            SuperviseExit::Exit => sup::OnExit::Exit,
            SuperviseExit::Serve => sup::OnExit::Serve,
        },
        stop_grace: Duration::from_secs(5),
    })
}

#[cfg(unix)]
#[derive(Args, Debug, Clone)]
struct FsAsArgs {
    /// The guest user to act as.
    #[arg(long)]
    user: String,
}

#[cfg(unix)]
#[derive(Args, Debug, Clone)]
struct TokenSyncArgs {
    /// Root-only source (the claim Secret file).
    #[arg(long, default_value = config::DEFAULT_TOKEN_FILE)]
    from: PathBuf,
    /// Target the driver reads with --await-token-file. Its directory is
    /// created root-owned 0755 so the driver's user cannot replace the file.
    #[arg(long)]
    to: PathBuf,
    /// User that owns the target (0600).
    #[arg(long, default_value = "cua")]
    owner: String,
    /// Poll interval in milliseconds.
    #[arg(long, default_value_t = 250)]
    interval_ms: u64,
    /// Accept a world-accessible source (default: only as root in a container).
    #[arg(long)]
    allow_world_readable: bool,
    /// Sync once and exit.
    #[arg(long)]
    once: bool,
}

#[derive(Args, Clone)]
struct JoinArgs {
    /// Relay URL, e.g. wss://relay.example.
    #[arg(long, env = "CUA_ENV_RELAY_URL")]
    relay: String,
    /// Computer credential for the relay (not the env token): a static relay
    /// token, or the computer token from `cua host setup` (account mode).
    #[arg(
        long,
        env = "CUA_RELAY_TOKEN",
        hide_env_values = true,
        required_unless_present = "relay_token_file"
    )]
    relay_token: Option<String>,
    /// File holding the relay credential; re-read before every reconnect.
    #[arg(long, env = "CUA_RELAY_TOKEN_FILE")]
    relay_token_file: Option<PathBuf>,
    /// Host policy (owner, allowlist, sharing) for account mode, reloaded
    /// when it changes. Written by `cua host setup`.
    #[arg(long, env = "CUA_HOST_POLICY")]
    host_policy: Option<PathBuf>,
    /// Pin the relay's assertion keys (JWKS file) instead of trusting the
    /// keys the relay sends on join.
    #[arg(long, env = "CUA_RELAY_JWKS")]
    relay_jwks: Option<PathBuf>,
    /// Where the persistent computer id lives.
    #[arg(long, env = "CUA_ENV_MACHINE_ID_FILE")]
    machine_id_file: Option<PathBuf>,
    /// Join as this computer id (a computer another device registered, for
    /// example a Space in your cloud): written to the computer id file, so
    /// a restart joins as the same computer.
    #[arg(long, env = "CUA_ENV_MACHINE_ID")]
    machine_id: Option<String>,
    /// The relay's assertion keys as JSON (`--relay-jwks` from the
    /// environment, for a guest that has no files yet).
    #[arg(
        long,
        env = "CUA_RELAY_JWKS_JSON",
        hide_env_values = true,
        conflicts_with = "relay_jwks"
    )]
    relay_jwks_json: Option<String>,
    /// Host policy as JSON (`--host-policy` from the environment): kept in
    /// the data directory 0600 and reloaded from there.
    #[arg(
        long,
        env = "CUA_HOST_POLICY_JSON",
        hide_env_values = true,
        conflicts_with = "host_policy"
    )]
    host_policy_json: Option<String>,
    /// Heartbeat interval in seconds.
    #[arg(long, default_value_t = 15)]
    heartbeat_secs: u64,
    #[command(flatten)]
    serve: ServeArgs,
}

/// Accepts the `CUA_SPACESD_*` spelling of every `CUA_ENV_*` variable (the
/// original names keep working), and the interim `CUA_GUESTD_*` spelling.
/// Precedence: `CUA_SPACESD_*`, then `CUA_GUESTD_*`, then `CUA_ENV_*`. Runs
/// first in `main`, while the process is still single-threaded.
fn promote_spacesd_env_vars() {
    let vars: Vec<_> = std::env::vars_os().collect();
    for prefix in ["CUA_GUESTD_", "CUA_SPACESD_"] {
        for (key, value) in &vars {
            if let Some(rest) = key.to_str().and_then(|k| k.strip_prefix(prefix)) {
                if !rest.is_empty() {
                    std::env::set_var(format!("CUA_ENV_{rest}"), value);
                }
            }
        }
    }
}

fn main() {
    // A hardware encoder probe child (see `cua_spacesd_desktop::encoder_probe`)
    // probes one backend, prints the result and exits.
    #[cfg(not(cua_headless))]
    cua_media_codec::probe::maybe_run_probe_child();
    // Before any thread or child: only this process keeps the capabilities
    // it was started with (see `cua_spacesd_server::privilege`).
    #[cfg(unix)]
    cua_spacesd_server::privilege::confine();
    cua_driver_core::build_info::init(GIT_SHA);
    promote_spacesd_env_vars();
    let cli = Cli::parse();
    let command = cli.command.unwrap_or(Command::Serve(cli.serve));
    // Hands the secrets on to the server it starts, and only to that.
    #[cfg(unix)]
    if let Command::Supervise(args) = command {
        std::process::exit(supervise(args));
    }
    // Still one thread and no child: nothing started from here on inherits
    // the token, the relay credential or the keychain password.
    secrets::take();
    #[cfg(not(cua_headless))]
    if let Command::Legacy { args } = command {
        legacy::main(args);
        return;
    }
    #[cfg(target_os = "linux")]
    if let Command::NewMachine = command {
        if let Err(error) = cua_spacesd_server::identity::run_helper_main() {
            eprintln!("cua-spacesd new-machine: {error}");
            std::process::exit(1);
        }
        return;
    }
    #[cfg(unix)]
    if let Command::FsAs(args) = &command {
        if let Err(error) = cua_spacesd_server::filesystem::runas::run_helper_main(&args.user) {
            eprintln!("cua-spacesd fs-as: {error}");
            std::process::exit(1);
        }
        return;
    }
    if let Command::Phone(args) = command {
        std::process::exit(phone::run(args));
    }
    if let Command::BuildInfo = command {
        println!(
            "{}",
            serde_json::to_string_pretty(&build_info()).expect("build info serializes")
        );
        return;
    }
    #[cfg(target_os = "macos")]
    if let Command::CheckPermissions = command {
        let status = platform_macos::permissions::current_status();
        println!(
            "{}",
            serde_json::to_string(&status).expect("permissions status serializes")
        );
        return;
    }
    // `serve` and `join` build the desktop provider, whose macOS driver
    // registry initializes the agent-cursor overlay when there is a GUI
    // session. That overlay only runs on the OS main thread, so the daemon runs
    // on a spawned thread and main enters the AppKit loop once the registry
    // exists, the same shape as `legacy::main`.
    #[cfg(target_os = "macos")]
    if matches!(command, Command::Serve(_) | Command::Join(_)) {
        std::thread::Builder::new()
            .name("cua-spacesd-serve".into())
            .spawn(move || finish(run(command)))
            .expect("spawn the cua-spacesd serve thread");
        cua_spacesd_desktop::wait_for_overlay_ready();
        platform_macos::cursor::overlay::run_on_main_thread();
        // Without a GUI session (or with the overlay off) that parks; the
        // serve thread owns the process exit.
        loop {
            std::thread::park();
        }
    }
    finish(run(command));
}

/// Runs a daemon command on a fresh multi-threaded runtime.
fn run(command: Command) -> Result<Exit, BoxError> {
    // At least two workers: a Space with one vCPU would otherwise run the
    // whole server on one thread, and any blocking call that waits on this
    // process itself (the Cua Volume is served from here) would stop it.
    let workers = std::thread::available_parallelism().map_or(2, |n| n.get().max(2));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build()
        .expect("tokio runtime");
    runtime.block_on(async move {
        match command {
            #[cfg(unix)]
            Command::TokenSync(args) => token_sync(args).await,
            Command::Serve(args) => serve(args, None).await,
            Command::Join(join) => {
                let serve_args = join.serve.clone();
                serve(serve_args, Some(join)).await
            }
            #[cfg(not(cua_headless))]
            Command::Doctor(args) => {
                let code = doctor::run(args).await;
                std::process::exit(code);
            }
            #[cfg(target_os = "linux")]
            Command::VolumeMount(args) => {
                let code = volume_mount::run(args).await;
                std::process::exit(code);
            }
            #[cfg(target_os = "linux")]
            Command::VolumeBind(args) => {
                let code = volume_mount::run_bind(args);
                std::process::exit(code);
            }
            #[cfg(target_os = "linux")]
            Command::VolumeHelper(args) => {
                let code = volume_mount::run_helper(args).await;
                std::process::exit(code);
            }
            #[cfg(target_os = "macos")]
            Command::CheckPermissions => unreachable!(),
            #[cfg(target_os = "linux")]
            Command::NewMachine => unreachable!(),
            #[cfg(unix)]
            Command::Supervise(_) => unreachable!(),
            #[cfg(unix)]
            Command::FsAs(_) => unreachable!(),
            #[cfg(not(cua_headless))]
            Command::Legacy { .. } => unreachable!(),
            Command::BuildInfo => unreachable!(),
            Command::Phone(_) => unreachable!(),
        }
    })
}

/// Ends the process for a finished daemon command.
fn finish(result: Result<Exit, BoxError>) {
    match result {
        Ok(Exit::Done) => std::process::exit(0),
        Ok(Exit::Restart) => restart(),
        Err(error) => {
            eprintln!("cua-spacesd: {error}");
            std::process::exit(1);
        }
    }
}

enum Exit {
    Done,
    Restart,
}

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// The log filter spec for `CUA_ENV_LOG` (`None`: not set): the spec, or
/// `info`, without the WireGuard library's own timer messages (`boringtun`)
/// unless the spec names it. It logs a warning every few seconds while a mesh
/// peer that went away is retried and an error when it gives up: normal churn
/// that would otherwise fill a host's log (every short-lived `cua` client
/// leaves one), including for hosts whose service was installed with
/// `CUA_ENV_LOG=info`. `CUA_ENV_LOG=info,boringtun=debug` brings them back.
fn log_filter_spec(env: Option<&str>) -> String {
    let base = env
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("info");
    if base.contains("boringtun") {
        base.to_owned()
    } else {
        format!("{base},boringtun=off")
    }
}

fn log_filter() -> tracing_subscriber::EnvFilter {
    let spec = log_filter_spec(std::env::var("CUA_ENV_LOG").ok().as_deref());
    tracing_subscriber::EnvFilter::try_new(&spec)
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(log_filter_spec(None)))
}

fn init_tracing() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(log_filter())
        .with_writer(std::io::stderr)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .try_init();
}

/// Resolves the token from every source (`--token`, `CUA_ENV_TOKEN`,
/// `--token-file` / `/run/cua/env-token`) before applying the bind policy,
/// so `--listen 0.0.0.0:3211` works with a token from any of them.
fn build_config(
    args: &ServeArgs,
    join: bool,
    env_token: Option<&str>,
) -> Result<(ServerConfig, Option<String>), BoxError> {
    if args.await_token_file {
        return build_await_config(args, join, env_token);
    }
    let mut resolved = config::resolve_token(args.token.as_deref(), env_token, &args.token_file)
        .map_err(|e| format!("reading {}: {e}", args.token_file.display()))?;
    // A joined machine is reachable through the relay, so it serves on
    // loopback only and always has a token. Without one (account mode: the
    // relay asserts callers' identity) a random local token is generated;
    // it never leaves this host.
    if join && resolved.is_none() {
        resolved = Some(config::ResolvedToken {
            token: random_token(),
            source: "generated (join)".into(),
        });
    }
    let has_token = resolved.is_some();
    let listen = match (args.listen, join) {
        (Some(listen), _) => listen,
        (None, true) => SocketAddr::from(([127, 0, 0, 1], args.port)),
        (None, false) => config::default_listen(has_token, args.port),
    };
    let config = ServerConfig {
        listen,
        token_source: resolved
            .as_ref()
            .map(|r| r.source.clone())
            .unwrap_or_else(|| "none".into()),
        insecure_bootstrap: args.insecure_bootstrap,
        // The first bootstrap Init persists its token where a restart reads it.
        bootstrap_token_file: (args.insecure_bootstrap && !has_token)
            .then(|| args.token_file.clone()),
        data_dir: args
            .data_dir
            .clone()
            .unwrap_or_else(config::default_data_dir),
        default_scrollback_bytes: args.scrollback_bytes,
        enable_mcp: !args.no_mcp,
        allow_guest_power: args.allow_guest_power,
        runtime_override: args.runtime.clone(),
        media_quic_port: args.quic_port,
        mesh_udp_port: args.mesh_udp_port,
        downloads_dir: args.downloads_dir.clone(),
        force_poll_watcher: args.poll_watcher,
        cursor_probe: args.cursor_probe,
        access_log: !args.no_access_log,
        machine_id_files: machine_id_files(),
        platform_uuid: cua_spacesd_server::identity::platform_uuid(),
        ..ServerConfig::default()
    };
    config::check_bind_policy(config.listen, has_token, config.insecure_bootstrap)?;
    Ok((config, resolved.map(|r| r.token)))
}

/// The machine-id files `Init{new_machine}` rewrites: systemd's and dbus's
/// on Linux, none elsewhere.
fn machine_id_files() -> Vec<PathBuf> {
    if cfg!(target_os = "linux") {
        cua_spacesd_server::identity::MACHINE_ID_PATHS
            .iter()
            .map(PathBuf::from)
            .collect()
    } else {
        Vec::new()
    }
}

/// `--await-token-file`: no token at start-up (the server reads and watches
/// the file itself); binds every interface by default.
fn build_await_config(
    args: &ServeArgs,
    join: bool,
    env_token: Option<&str>,
) -> Result<(ServerConfig, Option<String>), BoxError> {
    if join {
        return Err("--await-token-file is not supported with join".into());
    }
    if env_token.is_some_and(|t| !t.trim().is_empty())
        || args.token.as_deref().is_some_and(|t| !t.trim().is_empty())
    {
        return Err(
            "--await-token-file takes the token only from --token-file; unset CUA_ENV_TOKEN / --token"
                .into(),
        );
    }
    let config = ServerConfig {
        listen: args
            .listen
            .unwrap_or_else(|| config::default_listen(true, args.port)),
        token_source: format!("await-file:{}", args.token_file.display()),
        await_token_file: Some(args.token_file.clone()),
        token_poll_interval: Duration::from_millis(args.token_poll_ms.clamp(10, 60_000)),
        token_file_allow_world_readable:
            cua_spacesd_server::token_file::default_allow_world_readable(),
        data_dir: args
            .data_dir
            .clone()
            .unwrap_or_else(config::default_data_dir),
        default_scrollback_bytes: args.scrollback_bytes,
        enable_mcp: !args.no_mcp,
        allow_guest_power: args.allow_guest_power,
        runtime_override: args.runtime.clone(),
        media_quic_port: args.quic_port,
        mesh_udp_port: args.mesh_udp_port,
        downloads_dir: args.downloads_dir.clone(),
        force_poll_watcher: args.poll_watcher,
        cursor_probe: args.cursor_probe,
        access_log: !args.no_access_log,
        machine_id_files: machine_id_files(),
        platform_uuid: cua_spacesd_server::identity::platform_uuid(),
        ..ServerConfig::default()
    };
    config::check_bind_policy(config.listen, false, true)?;
    Ok((config, None))
}

/// `token-sync`: runs as root next to an unprivileged driver.
#[cfg(unix)]
async fn token_sync(args: TokenSyncArgs) -> Result<Exit, BoxError> {
    use cua_spacesd_server::token_file::{default_allow_world_readable, TokenFileSync};
    init_tracing();
    let user = cua_spacesd_server::process::spawn::lookup_user(&args.owner)
        .map_err(|e| format!("owner {:?}: {e}", args.owner))?;
    if let Some(dir) = args.to.parent() {
        if !dir.exists() {
            std::fs::create_dir_all(dir)?;
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755))?;
        }
    }
    let sync = TokenFileSync {
        from: args.from.clone(),
        to: args.to.clone(),
        owner: Some((user.uid, user.gid)),
        interval: Duration::from_millis(args.interval_ms.clamp(10, 60_000)),
        allow_world_readable: args.allow_world_readable || default_allow_world_readable(),
    };
    if args.once {
        sync.sync_once(None)?;
        return Ok(Exit::Done);
    }
    tracing::info!(from = %args.from.display(), to = %args.to.display(), owner = %args.owner, "token sync running");
    let stop = tokio_util::sync::CancellationToken::new();
    {
        let stop = stop.clone();
        tokio::spawn(async move {
            wait_for_signal().await;
            stop.cancel();
        });
    }
    sync.run(stop).await;
    Ok(Exit::Done)
}

/// 64 hex characters from the OS RNG (two v4 UUIDs: 244 random bits).
fn random_token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

/// Source revision baked in at build time (`CUA_SPACESD_GIT_SHA`, set by
/// build.rs from the build environment or `git rev-parse HEAD`).
pub(crate) const GIT_SHA: &str = env!("CUA_SPACESD_GIT_SHA");

/// `cua-spacesd build-info`.
fn build_info() -> serde_json::Value {
    let tools = platform_tools()
        .map(|t| cua_spacesd_server::services::driver::tool_infos(&t.admission_inventory()))
        .unwrap_or_default();
    let driver_version = cua_driver_core::protocol::initialize_result()["serverInfo"]["version"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "protocol_version": cua_proto::ENV_PROTOCOL_VERSION,
        "protocol_revision": cua_proto::ENV_PROTOCOL_REVISION,
        "git_sha": GIT_SHA,
        "exe_sha256": cua_driver_core::build_info::exe_sha256().unwrap_or_default(),
        "cua_driver_version": driver_version,
        "tools_sha256": cua_spacesd_client::diagnose::tools_sha256(&tools),
        "tools_count": tools.len(),
        "codecs_compiled": cua_media_codec::probe::compiled_backends()
            .iter()
            .map(|b| format!("{b:?}").to_lowercase())
            .collect::<Vec<_>>(),
        "target": format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
    })
}

/// This platform's cua-driver, which ends its sessions left idle.
pub(crate) fn platform_tools() -> Option<Arc<dyn cua_driver_core::server::ToolProvider>> {
    // The static headless build has no desktop to drive.
    #[cfg(any(
        all(target_os = "linux", not(cua_headless)),
        target_os = "macos",
        target_os = "windows"
    ))]
    {
        #[cfg(target_os = "linux")]
        let register = platform_linux::register_tools;
        #[cfg(target_os = "macos")]
        let register = platform_macos::register_tools;
        #[cfg(target_os = "windows")]
        let register = platform_windows::register_tools;
        let Ok(driver) = cua_driver_core::wire::Wire::for_process(|| {
            Ok::<_, std::convert::Infallible>(register())
        });
        Some(driver)
    }
    #[cfg(not(any(
        all(target_os = "linux", not(cua_headless)),
        target_os = "macos",
        target_os = "windows"
    )))]
    None
}

async fn serve(args: ServeArgs, join: Option<JoinArgs>) -> Result<Exit, BoxError> {
    let env_token = secrets::get("CUA_ENV_TOKEN");
    let (config, token) = build_config(&args, join.is_some(), env_token.as_deref())?;
    if args.print_config {
        let machine_id_file = join.as_ref().map(|j| {
            j.machine_id_file
                .clone()
                .unwrap_or_else(|| config.data_dir.join("id"))
        });
        let printed = serde_json::json!({
            "version": env!("CARGO_PKG_VERSION"),
            "protocol_version": cua_proto::ENV_PROTOCOL_VERSION,
            "protocol_revision": cua_proto::ENV_PROTOCOL_REVISION,
            "server": config,
            "driver_registry": !args.no_driver,
            "direct_host_policy": args.direct_host_policy,
            "join": join.as_ref().map(|j| serde_json::json!({
                "relay": j.relay,
                "relay_token_file": j.relay_token_file,
                "host_policy": j.host_policy,
                "relay_jwks": j.relay_jwks,
                "machine_id_file": machine_id_file,
                "heartbeat_secs": j.heartbeat_secs,
            })),
        });
        println!("{}", serde_json::to_string_pretty(&printed)?);
        return Ok(Exit::Done);
    }
    init_tracing();
    let mut config = config;
    // No display to serve: run the core services only. Without this, the
    // desktop services start anyway and keep polling for a display that
    // never comes (about a tenth of a core per idle guest under gVisor).
    let no_desktop = args.no_desktop
        || cfg!(cua_headless)
        || {
            let display = display_available();
            if !display {
                tracing::info!(
                "no display (no X11 socket for $DISPLAY, no Wayland socket); serving the core services only"
            );
            }
            !display
        };
    // Bind the QUIC media socket before publishing the config so
    // `media_quic_port` is the port actually in use (0 when unavailable).
    let quic_socket = if no_desktop || config.media_quic_port == 0 {
        config.media_quic_port = 0;
        None
    } else {
        let address = SocketAddr::new(config.listen.ip(), config.media_quic_port);
        match std::net::UdpSocket::bind(address) {
            Ok(socket) => {
                config.media_quic_port = socket
                    .local_addr()
                    .map(|a| a.port())
                    .unwrap_or(config.media_quic_port);
                Some(socket)
            }
            Err(error) => {
                tracing::warn!(%address, %error, "QUIC media disabled; media stays on the /media WebSocket");
                config.media_quic_port = 0;
                None
            }
        }
    };
    let ctx = ServerContext::new(config, token);
    let mut builder = ServerBuilder::new(ctx.clone());
    // The desktop services (Computer, Windows, Accessibility, Stream,
    // Presence and the /media socket). The provider also supplies the
    // cua-driver registry it drives, so the Driver service and /mcp share one
    // registry (and one cursor overlay) with it.
    #[cfg(not(cua_headless))]
    let desktop_tools = {
        let desktop = if no_desktop {
            None
        } else {
            // Probe the hardware encoders now, each in a child that is killed
            // if its GPU driver hangs, so `GetCapabilities` never waits on one.
            if let Ok(isolation) = cua_media_codec::probe::Isolation::current_exe(
                cua_spacesd_desktop::encoder_probe::PROBE_CHILD_TIMEOUT,
            ) {
                cua_spacesd_desktop::encoder_probe::start_host_probe(isolation);
            }
            match cua_spacesd_desktop::grpc::DesktopServiceProvider::for_host(ctx.clone()) {
                Ok(provider) => Some(provider),
                Err(error) => {
                    tracing::warn!(%error, "desktop services unavailable; serving the core services only");
                    None
                }
            }
        };
        let desktop_tools = desktop.is_some();
        if let Some(provider) = desktop {
            if let Some(socket) = quic_socket {
                if let Err(error) = provider.start_quic_on(socket) {
                    tracing::warn!(%error, "QUIC media listener failed; media stays on the /media WebSocket");
                }
            }
            builder = builder.provider(Arc::new(provider));
        }
        desktop_tools
    };
    // The static headless build has no desktop services (and so no QUIC).
    #[cfg(cua_headless)]
    let desktop_tools = {
        drop(quic_socket);
        false
    };
    if !args.no_driver && !desktop_tools {
        if let Some(tools) = platform_tools() {
            builder = builder.tools(tools);
        }
    }
    // A host (`join` with a host policy, or `serve` with a direct host
    // policy) serves `HostSpacesService`: it provides Spaces when its
    // policy says so, through its cua daemon.
    let direct_host_policy = match &join {
        Some(_) => None,
        None => args.direct_host_policy.clone(),
    };
    if let Some(policy) = join
        .as_ref()
        .and_then(|j| j.host_policy.clone())
        .or_else(|| direct_host_policy.clone())
    {
        builder = builder.provider(Arc::new(
            cua_spacesd_server::host_spaces::HostSpacesProvider::new(policy),
        ));
    }
    // SystemService.Diagnose runs the doctor against this server.
    #[cfg(not(cua_headless))]
    {
        builder = builder.diagnoser(Arc::new(cua_spacesd_doctor::ServerDiagnoser {
            manifest_path: None,
            artifacts_dir: None,
        }));
    }
    let server = builder.build();
    let listener = cua_spacesd_server::bind(&ctx).await?;
    let addr = listener.local_addr()?;
    tracing::info!(
        %addr,
        token = %ctx.config().token_source,
        stubbed = ?server.manifest().stubbed_services,
        "cua-spacesd {} serving",
        env!("CARGO_PKG_VERSION")
    );

    let shutdown = ctx.shutdown_token();
    // In a macOS VM, the host reaches this server over vsock as well as
    // over the VM network (which macOS Local Network privacy and VPNs can
    // block on the host).
    #[cfg(target_os = "macos")]
    cua_spacesd::vsock_agent::start();
    // Cua Driver for the coding agents on this Mac, as this process's own
    // child (on unless CUA_SPACESD_EMBEDDED_DRIVER=0; see embedded_driver).
    // It follows only the person's "Let agents use apps on this Mac"
    // switch, never `--no-desktop` or `--no-driver`: those are about
    // remote callers (sharing this desktop, the Driver service and /mcp),
    // and a Mac that keeps its screen private still lets its own coding
    // agents use its apps.
    #[cfg(all(target_os = "macos", not(cua_headless)))]
    let _embedded_driver = embedded_driver::spawn(shutdown.clone());
    // A direct host starts its cua daemon, which reopens the ports it
    // forwards to the Spaces it provides.
    if let Some(policy) = direct_host_policy {
        tokio::spawn(cua_spacesd_server::host_spaces::wake_daemon(policy));
    }
    {
        let ctx = ctx.clone();
        tokio::spawn(async move {
            wait_for_signal().await;
            tracing::info!("signal received; shutting down");
            ctx.request_shutdown(false);
        });
    }
    if join.is_none() {
        if let Some(policy) = &args.tailnet_identity_policy {
            tracing::info!(policy = %policy.display(), "tailnet callers are identified by their tailnet login");
            ctx.auth()
                .set_external(Arc::new(cua_spacesd_server::tailnet::TailnetAuth::new(
                    policy.clone(),
                )));
        }
    }
    if let Some(join) = join {
        let id_file = join
            .machine_id_file
            .clone()
            .unwrap_or_else(|| ctx.config().data_dir.join("id"));
        if let Some(id) = join
            .machine_id
            .as_deref()
            .map(str::trim)
            .filter(|i| !i.is_empty())
        {
            if !cua_relay::valid_machine_id(id) {
                return Err(format!("CUA_ENV_MACHINE_ID: invalid computer id {id:?}").into());
            }
            cua_spacesd::write_private_file(&id_file, format!("{id}\n").as_bytes())?;
        }
        let machine_id = cua_relay::client::load_or_create_machine_id(&id_file)?;
        let host_policy = match join
            .host_policy_json
            .as_deref()
            .filter(|j| !j.trim().is_empty())
        {
            Some(json) => {
                serde_json::from_str::<serde_json::Value>(json)
                    .map_err(|e| format!("CUA_HOST_POLICY_JSON: {e}"))?;
                let path = ctx.config().data_dir.join("host-policy.json");
                cua_spacesd::write_private_file(&path, json.as_bytes())?;
                Some(path)
            }
            None => join.host_policy.clone(),
        };
        let mut join_config = cua_relay::client::JoinConfig::new(
            join.relay.clone(),
            join.relay_token.clone().unwrap_or_default(),
            machine_id.clone(),
            addr,
        );
        join_config.version = env!("CARGO_PKG_VERSION").into();
        join_config.heartbeat = Duration::from_secs(join.heartbeat_secs.max(2));
        join_config.relay_token_file = join.relay_token_file.clone();
        if let Some(pinned) = &join.relay_jwks {
            join_config.account.pin_jwks_file(pinned)?;
        }
        if let Some(json) = join
            .relay_jwks_json
            .as_deref()
            .filter(|j| !j.trim().is_empty())
        {
            join_config
                .account
                .pin_jwks_json(json)
                .map_err(|e| format!("CUA_RELAY_JWKS_JSON: {e}"))?;
        }
        // A host deletes the Spaces its owner deleted while it was removed
        // from the account, each time it dials the relay
        // (cua_spacesd_server::pending_deletions).
        if let Some(policy) = host_policy.clone() {
            let dialing = Arc::new(tokio::sync::Notify::new());
            join_config.dialing = Some(dialing.clone());
            let mut pending = cua_spacesd_server::pending_deletions::PendingDeletionsConfig::new(
                join.relay.clone(),
                machine_id.clone(),
                join.relay_token.clone().unwrap_or_default(),
                dialing,
            );
            pending.relay_token_file = join.relay_token_file.clone();
            tokio::spawn(cua_spacesd_server::pending_deletions::run(
                pending,
                Arc::new(cua_spacesd_server::pending_deletions::DaemonDeleter::new(
                    policy,
                )),
                shutdown.clone(),
            ));
        }
        // Account mode: relay-signed principal assertions authorize
        // callers (in addition to the local token).
        ctx.auth().set_external(Arc::new(
            cua_spacesd_server::relay_account::RelayAssertionAuth::new(
                machine_id.clone(),
                join_config.account.clone(),
                host_policy,
            )
            // Phones are answered only while the `mobile` experiment is on, and
            // reach what a Space is, never this computer's own services.
            .with_phone(Arc::new(
                cua_spacesd_server::phone_control::PhoneControl::in_data_dir(
                    &ctx.config().data_dir,
                ),
            )),
        ));
        ctx.mark_joined_at_start();
        tracing::info!(relay = %join.relay, machine = %machine_id, "joining relay; clients connect to <relay>/m/{machine_id}");
        // The WireGuard®-based mesh next to the relay connection, when
        // allowed (`CUA_MESH`, see cua_mesh::policy) and the relay
        // coordinates one: end-to-end encrypted, direct when possible. The
        // relay path stays for clients that lack it.
        let mesh = ctx.mesh_host_config(
            &join.relay,
            join.relay_token.as_deref().unwrap_or_default(),
            join.relay_token_file.clone(),
            &machine_id,
            join_config.account.clone(),
            addr,
        );
        tokio::spawn(cua_spacesd_server::mesh_host::run(mesh, shutdown.clone()));
        tokio::spawn(cua_relay::client::run(join_config, shutdown.clone()));
    }
    server.serve(listener).await?;
    Ok(if ctx.restart_requested() {
        // The restarted process reads its token from the environment first.
        // A token installed while running (a warm-pool claim, an `Init`
        // rotation) must win, or the Space comes back with the token it was
        // booted with and rejects its own clients.
        let current = ctx.auth().token();
        for key in restart_token_vars(&ctx.config().token_source, |k| secrets::get(k).is_some()) {
            if let Some(token) = &current {
                secrets::set(key, token);
            }
        }
        Exit::Restart
    } else {
        Exit::Done
    })
}

/// The environment variables that carry the token the process started with
/// (`token_source` is `env:CUA_ENV_TOKEN` then), and so must carry the
/// current one across a restart. A token from a file or a flag is not in the
/// environment, and `CUA_SPACESD_TOKEN`, when set, overrides `CUA_ENV_TOKEN`
/// at start-up, so it is updated too.
fn restart_token_vars(token_source: &str, is_set: impl Fn(&str) -> bool) -> Vec<&'static str> {
    if !token_source.starts_with("env:") {
        return Vec::new();
    }
    ["CUA_ENV_TOKEN", "CUA_SPACESD_TOKEN", "CUA_GUESTD_TOKEN"]
        .into_iter()
        .filter(|k| *k == "CUA_ENV_TOKEN" || is_set(k))
        .collect()
}

/// Whether this machine has a display for the desktop services: always off
/// Linux; on Linux, a Wayland socket (`$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY`)
/// or the X11 socket of a local `$DISPLAY` (a remote `host:N` display is
/// taken as present). A desktop image starts cua-spacesd after its display
/// (`start-spacesd.sh` waits for it), so a missing socket means a headless
/// guest, not a display that is still starting.
fn display_available() -> bool {
    if !cfg!(target_os = "linux") {
        return true;
    }
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    linux_display_available(
        var("DISPLAY").as_deref(),
        var("WAYLAND_DISPLAY").as_deref(),
        var("XDG_RUNTIME_DIR").as_deref(),
        std::path::Path::new("/tmp/.X11-unix"),
    )
}

fn linux_display_available(
    display: Option<&str>,
    wayland: Option<&str>,
    runtime_dir: Option<&str>,
    x11_dir: &std::path::Path,
) -> bool {
    if let Some(w) = wayland {
        let socket = if w.starts_with('/') {
            PathBuf::from(w)
        } else {
            match runtime_dir {
                Some(dir) => std::path::Path::new(dir).join(w),
                None => PathBuf::from(w),
            }
        };
        if socket.exists() {
            return true;
        }
    }
    let Some(display) = display else {
        return false;
    };
    let (host, rest) = display.split_once(':').unwrap_or((display, ""));
    if !host.is_empty() && host != "unix" {
        return true;
    }
    let number = rest.split('.').next().unwrap_or("");
    if number.is_empty() {
        return false;
    }
    let path = x11_dir.join(format!("X{number}"));
    if path.exists() {
        return true;
    }
    #[cfg(target_os = "linux")]
    return probe_abstract_x11(&path).is_ok();
    #[cfg(not(target_os = "linux"))]
    false
}

// Linux X servers can listen only on the abstract address, which has the
// same name as the filesystem socket with a leading NUL. Never block daemon
// startup waiting for space in the server's connection queue.
#[cfg(target_os = "linux")]
fn probe_abstract_x11(path: &std::path::Path) -> std::io::Result<()> {
    use socket2::{Domain, SockAddr, Socket, Type};

    let mut name = std::ffi::OsString::from("\0");
    name.push(path);
    let addr = SockAddr::unix(name)?;
    let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
    socket.set_nonblocking(true)?;
    socket.connect(&addr)
}

async fn wait_for_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
        tokio::select! {
            _ = term.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Where to start this program again. After an upgrade replaced the binary,
/// Linux reports the running one as `<path> (deleted)`; the new one is at
/// `<path>`.
fn restart_exe(current: PathBuf) -> PathBuf {
    let replaced = current
        .to_str()
        .and_then(|path| path.strip_suffix(" (deleted)"))
        .map(PathBuf::from);
    match replaced {
        Some(path) if !current.exists() && path.exists() => path,
        _ => current,
    }
}

/// Re-executes the current binary with the same arguments and the secrets
/// taken out of the environment at start-up.
fn restart() {
    let exe = restart_exe(std::env::current_exe().expect("current executable"));
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        let error = std::process::Command::new(exe)
            .args(args)
            .envs(secrets::held())
            .exec();
        eprintln!("cua-spacesd: re-exec failed: {error}");
        std::process::exit(1);
    }
    #[cfg(not(unix))]
    {
        match std::process::Command::new(exe)
            .args(args)
            .envs(secrets::held())
            .spawn()
        {
            Ok(_) => std::process::exit(0),
            Err(error) => {
                eprintln!("cua-spacesd: restart failed: {error}");
                std::process::exit(1);
            }
        }
    }
}

#[cfg(all(test, not(cua_headless)))]
mod tests {
    #[cfg(target_os = "linux")]
    #[test]
    fn detects_an_abstract_only_x11_display() {
        use std::os::linux::net::SocketAddrExt;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::net::{SocketAddr, UnixListener};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("X1");
        let addr = SocketAddr::from_abstract_name(path.as_os_str().as_bytes()).unwrap();
        let listener = UnixListener::bind_addr(&addr).unwrap();
        let avail = |d| super::linux_display_available(Some(d), None, None, dir.path());

        assert!(!path.exists());
        assert!(avail(":1"));
        assert!(avail("unix:1.0"));
        assert!(!avail(":2"));
        drop(listener);
        assert!(!avail(":1"));
    }

    #[test]
    fn a_display_needs_its_socket() {
        let dir = tempfile::tempdir().unwrap();
        let x11 = dir.path().join("x11");
        std::fs::create_dir_all(&x11).unwrap();
        let avail = |d, w, r| super::linux_display_available(d, w, r, &x11);
        // A headless guest: DISPLAY is set by the image, but no X server runs.
        assert!(!avail(Some(":1"), None, None));
        assert!(!avail(None, None, None));
        std::fs::write(x11.join("X1"), b"").unwrap();
        assert!(avail(Some(":1"), None, None));
        assert!(avail(Some(":1.0"), None, None));
        assert!(avail(Some("unix:1"), None, None));
        assert!(!avail(Some(":2"), None, None));
        // A remote display cannot be checked locally.
        assert!(avail(Some("10.0.0.2:0"), None, None));
        // Wayland: the socket in XDG_RUNTIME_DIR.
        let rt = dir.path().join("run");
        std::fs::create_dir_all(&rt).unwrap();
        let rt_s = rt.to_str().unwrap();
        assert!(!avail(None, Some("wayland-0"), Some(rt_s)));
        std::fs::write(rt.join("wayland-0"), b"").unwrap();
        assert!(avail(None, Some("wayland-0"), Some(rt_s)));
    }

    use super::*;

    #[cfg(all(target_os = "linux", not(cua_headless)))]
    #[tokio::test]
    async fn fallback_platform_tools_install_recording_support() {
        if std::env::var_os("CUA_TEST_RECORDING_WIRING").is_none() {
            let home = tempfile::tempdir().unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tests::fallback_platform_tools_install_recording_support",
                    "--nocapture",
                ])
                .env("CUA_TEST_RECORDING_WIRING", "1")
                .env("HOME", home.path())
                .env_remove("DISPLAY")
                .env_remove("WAYLAND_DISPLAY")
                .env_remove("CUA_WAYLAND_NEST")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let tools = platform_tools().unwrap();
        let directory = tempfile::tempdir().unwrap();
        let video_error =
            match cua_driver_core::video::start_video(&directory.path().join("probe.mp4")) {
                Ok(video) => {
                    let _ = video.stop();
                    String::new()
                }
                Err(error) => error.to_string(),
            };
        for (name, args) in [
            (
                "start_recording",
                serde_json::json!({"output_dir": directory.path()}),
            ),
            ("set_config", serde_json::json!({"max_image_dimension": 0})),
            ("stop_recording", serde_json::json!({})),
        ] {
            let result = tools.invoke_tool(name, args).await.unwrap();
            assert_ne!(result["isError"], true, "{result}");
        }
        let evidence: serde_json::Value = serde_json::from_slice(
            &std::fs::read(directory.path().join("turn-00001/evidence.json")).unwrap(),
        )
        .unwrap();
        for phase in ["before", "after"] {
            assert_ne!(
                evidence[phase]["screenshot"]["classification"], "capture_hook_unavailable",
                "{evidence}"
            );
        }
        assert!(
            !video_error.contains("no video backend registered"),
            "{video_error}"
        );
    }

    /// The WireGuard library's retry/expiry messages stay out of the log
    /// (also when a service was installed with `CUA_ENV_LOG=info`), unless
    /// the filter names them.
    #[test]
    fn the_log_filter_hides_the_wireguard_timers_unless_asked_for() {
        use std::io::Write;
        #[derive(Clone, Default)]
        struct Buf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl Write for Buf {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Buf {
            type Writer = Buf;
            fn make_writer(&'a self) -> Buf {
                self.clone()
            }
        }
        let run = |spec: Option<&str>| {
            let buf = Buf::default();
            let subscriber = tracing_subscriber::fmt()
                .with_env_filter(tracing_subscriber::EnvFilter::new(log_filter_spec(spec)))
                .with_writer(buf.clone())
                .finish();
            tracing::subscriber::with_default(subscriber, || {
                tracing::warn!(target: "boringtun::noise::timers", "HANDSHAKE(REKEY_TIMEOUT)");
                tracing::error!(target: "boringtun::noise::timers", "CONNECTION_EXPIRED(REKEY_ATTEMPT_TIME)");
                tracing::warn!(target: "cua_mesh::node", "kept warning");
            });
            let bytes = buf.0.lock().unwrap().clone();
            String::from_utf8(bytes).unwrap()
        };
        for spec in [None, Some(""), Some("info"), Some("debug"), Some(" warn ")] {
            let out = run(spec);
            assert!(
                !out.contains("HANDSHAKE") && !out.contains("CONNECTION_EXPIRED"),
                "{spec:?}: {out}"
            );
            assert!(out.contains("kept warning"), "{spec:?}: {out}");
        }
        let out = run(Some("info,boringtun=debug"));
        assert!(
            out.contains("HANDSHAKE") && out.contains("CONNECTION_EXPIRED"),
            "{out}"
        );
    }

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(std::iter::once("cua-spacesd").chain(args.iter().copied())).unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn supervise_takes_the_images_command_after_the_dashes() {
        let cli = parse(&[
            "supervise",
            "--user",
            "node",
            "--workdir",
            "/app",
            "--on-exit",
            "serve",
            "--",
            "docker-entrypoint.sh",
            "node",
            "--inspect",
        ]);
        let Some(Command::Supervise(a)) = cli.command else {
            panic!("not supervise")
        };
        assert_eq!(a.user.as_deref(), Some("node"));
        assert_eq!(a.workdir, Some(PathBuf::from("/app")));
        assert_eq!(a.on_exit, SuperviseExit::Serve);
        assert_eq!(a.command, ["docker-entrypoint.sh", "node", "--inspect"]);
        assert_eq!(
            a.hide_env,
            secrets::ENV_VARS,
            "the Space's secrets are kept from the command"
        );
        // No command at all: cua-spacesd alone, and the Space ends with the
        // command by default.
        let Some(Command::Supervise(bare)) = parse(&["supervise"]).command else {
            panic!("not supervise")
        };
        assert!(bare.command.is_empty() && bare.on_exit == SuperviseExit::Exit);
    }

    #[test]
    fn default_command_is_serve_with_flags() {
        let cli = parse(&["--port", "4000", "--print-config"]);
        assert!(cli.command.is_none());
        assert_eq!(cli.serve.port, 4000);
        assert!(cli.serve.print_config);
    }

    /// Cua Spaces Local runs its host next to a Stable one: its ports come
    /// from flags, and the defaults stay what every release has used.
    #[test]
    fn the_ports_follow_the_flags_and_default_to_3211_3212_3212() {
        let dir = tempfile::tempdir().unwrap();
        let token_file = dir.path().join("env-token");
        let token_file = token_file.to_str().unwrap();
        let (config, _) =
            build_config(&parse(&["--token-file", token_file]).serve, false, None).unwrap();
        assert_eq!(config.listen.port(), 3211);
        assert_eq!(config.media_quic_port, 3212);
        assert_eq!(config.mesh_udp_port, 3212);
        assert_eq!(
            serde_json::to_value(&config).unwrap()["mesh_udp_port"],
            3212,
            "--print-config shows it"
        );

        let local = parse(&[
            "--token-file",
            token_file,
            "--port",
            "3221",
            "--quic-port",
            "3222",
            "--mesh-udp-port",
            "3222",
        ]);
        assert_eq!(local.serve.mesh_udp_port, 3222);
        let (config, _) = build_config(&local.serve, false, None).unwrap();
        assert_eq!(config.listen.port(), 3221);
        assert_eq!(config.media_quic_port, 3222);
        assert_eq!(config.mesh_udp_port, 3222);

        // The same flags on `join` (what the host service runs), and in
        // await-token-file mode.
        let cli = parse(&[
            "join",
            "--relay",
            "wss://relay.example",
            "--relay-token",
            "r",
            "--token-file",
            token_file,
            "--mesh-udp-port",
            "3222",
        ]);
        let Some(Command::Join(join)) = cli.command else {
            panic!("not join")
        };
        let (config, _) = build_config(&join.serve, true, None).unwrap();
        assert_eq!(config.mesh_udp_port, 3222);
        let args = parse(&[
            "--await-token-file",
            "--token-file",
            token_file,
            "--mesh-udp-port",
            "3222",
        ])
        .serve;
        let (config, _) = build_await_config(&args, false, None).unwrap();
        assert_eq!(config.mesh_udp_port, 3222);

        assert!(Cli::try_parse_from(["cua-spacesd", "--mesh-udp-port", "no"]).is_err());
    }

    #[test]
    fn join_binds_loopback_with_a_token() {
        let dir = tempfile::tempdir().unwrap();
        let cli = parse(&[
            "join",
            "--relay",
            "wss://relay.example",
            "--relay-token",
            "r",
            "--token-file",
            dir.path().join("missing").to_str().unwrap(),
        ]);
        let Some(Command::Join(join)) = cli.command else {
            panic!()
        };
        // No token: a random local one is generated.
        let (config, token) = build_config(&join.serve, true, None).unwrap();
        assert!(config.listen.ip().is_loopback());
        assert_eq!(token.as_deref().map(str::len), Some(64));
        assert_eq!(config.token_source, "generated (join)");
        let (config, token) = build_config(&join.serve, true, Some("t")).unwrap();
        assert!(config.listen.ip().is_loopback());
        assert_eq!(token.as_deref(), Some("t"));
    }

    fn public_listen(dir: &tempfile::TempDir) -> ServeArgs {
        let mut args = parse(&["--listen", "0.0.0.0:3211"]).serve;
        args.token_file = dir.path().join("env-token");
        args
    }

    #[test]
    fn non_loopback_without_any_token_is_refused_unless_bootstrapping() {
        let dir = tempfile::tempdir().unwrap();
        let mut args = public_listen(&dir);
        let error = build_config(&args, false, None).unwrap_err().to_string();
        assert!(error.contains("without a token"), "{error}");
        // Empty values do not count as a token.
        std::fs::write(&args.token_file, "\n").unwrap();
        assert!(build_config(&args, false, Some("  ")).is_err());
        args.insecure_bootstrap = true;
        let (config, _) = build_config(&args, false, None).unwrap();
        assert_eq!(
            config.bootstrap_token_file.as_deref(),
            Some(args.token_file.as_path())
        );
        // With a token there is nothing to bootstrap or persist.
        let (config, _) = build_config(&args, false, Some("t")).unwrap();
        assert!(config.bootstrap_token_file.is_none());
    }

    #[test]
    fn non_loopback_accepts_a_token_from_the_flag() {
        let dir = tempfile::tempdir().unwrap();
        let mut args = public_listen(&dir);
        args.token = Some("flag-token".into());
        let (config, token) = build_config(&args, false, None).unwrap();
        assert_eq!(config.listen.to_string(), "0.0.0.0:3211");
        assert_eq!(
            (token.as_deref(), config.token_source.as_str()),
            (Some("flag-token"), "flag")
        );
    }

    #[test]
    fn non_loopback_accepts_a_token_from_cua_env_token() {
        let dir = tempfile::tempdir().unwrap();
        let args = public_listen(&dir);
        let (config, token) = build_config(&args, false, Some("env-token")).unwrap();
        assert_eq!(token.as_deref(), Some("env-token"));
        assert_eq!(config.token_source, "env:CUA_ENV_TOKEN");
    }

    #[test]
    fn non_loopback_accepts_a_token_from_the_token_file() {
        let dir = tempfile::tempdir().unwrap();
        let args = public_listen(&dir);
        std::fs::write(&args.token_file, "file-token\n").unwrap();
        let (config, token) = build_config(&args, false, None).unwrap();
        assert_eq!(token.as_deref(), Some("file-token"));
        assert!(
            config.token_source.starts_with("file:"),
            "{}",
            config.token_source
        );
    }

    #[test]
    fn token_file_defaults_to_run_cua_env_token_and_listen_defaults_follow_the_token() {
        let args = parse(&[]).serve;
        assert_eq!(
            args.token_file,
            std::path::PathBuf::from("/run/cua/env-token")
        );
        let dir = tempfile::tempdir().unwrap();
        let mut args = args;
        args.token_file = dir.path().join("env-token");
        let (open, _) = build_config(&args, false, None).unwrap();
        assert_eq!(open.listen.to_string(), "127.0.0.1:3211");
        let (public, _) = build_config(&args, false, Some("t")).unwrap();
        assert_eq!(public.listen.to_string(), "0.0.0.0:3211");
    }

    #[test]
    fn await_token_file_binds_public_without_a_token() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("env-token");
        let args = parse(&["--await-token-file", "--token-file", file.to_str().unwrap()]).serve;
        let (config, token) = build_config(&args, false, None).unwrap();
        assert!(token.is_none());
        assert_eq!(config.listen.to_string(), "0.0.0.0:3211");
        assert_eq!(config.await_token_file.as_deref(), Some(file.as_path()));
        assert!(config.token_source.starts_with("await-file:"));
        assert_eq!(config.token_poll_interval, Duration::from_millis(500));
        // Even a token already in the file is left to the server's watcher.
        std::fs::write(&file, "0123456789abcdef0123").unwrap();
        assert!(build_config(&args, false, None).unwrap().1.is_none());
        // Empty CUA_ENV_TOKEN is fine; a real one is a configuration error.
        assert!(build_config(&args, false, Some(" ")).is_ok());
        let error = build_config(&args, false, Some("t"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("--await-token-file"), "{error}");
        assert!(build_config(&args, true, None).is_err(), "join");
        // Flag conflicts.
        assert!(Cli::try_parse_from(["x", "--await-token-file", "--token", "t"]).is_err());
        assert!(Cli::try_parse_from(["x", "--await-token-file", "--insecure-bootstrap"]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn token_sync_parses() {
        let cli = parse(&["token-sync", "--to", "/run/cua-env/env-token", "--once"]);
        let Some(Command::TokenSync(args)) = cli.command else {
            panic!()
        };
        assert_eq!(args.from, std::path::PathBuf::from("/run/cua/env-token"));
        assert_eq!(args.owner, "cua");
        assert!(args.once);
    }

    #[test]
    fn doctor_parses() {
        let cli = parse(&[
            "doctor",
            "--strict",
            "--format",
            "junit",
            "--effects",
            "virtual",
            "--only",
            "stream,auth",
            "--skip",
            "audio",
            "--timeout",
            "90",
        ]);
        let Some(Command::Doctor(args)) = cli.command else {
            panic!()
        };
        assert!(args.strict);
        assert_eq!(args.format(), doctor::Format::Junit);
        assert_eq!(args.only, ["stream", "auth"]);
        assert_eq!(args.skip, ["audio"]);
        assert_eq!(args.timeout, 90);
        let cli = parse(&["doctor", "--json"]);
        let Some(Command::Doctor(args)) = cli.command else {
            panic!()
        };
        assert_eq!(args.format(), doctor::Format::Json);
        assert!(Cli::try_parse_from(["x", "doctor", "--effects", "any"]).is_err());
        let cli = parse(&[
            "doctor",
            "--expect",
            "cua-driver=git:abcdef1",
            "--expect",
            "cua-spacesd=0.1.0",
        ]);
        let Some(Command::Doctor(args)) = cli.command else {
            panic!()
        };
        assert_eq!(args.expect, ["cua-driver=git:abcdef1", "cua-spacesd=0.1.0"]);
    }

    #[test]
    fn build_info_names_the_build() {
        let info = build_info();
        assert_eq!(info["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(info["protocol_revision"], cua_proto::ENV_PROTOCOL_REVISION);
        assert_eq!(info["tools_sha256"].as_str().unwrap().len(), 64);
        assert!(info["codecs_compiled"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c == "openh264"));
    }

    #[test]
    fn legacy_passes_arguments_through() {
        let cli = parse(&["legacy", "--socket", "/tmp/x.sock"]);
        let Some(Command::Legacy { args }) = cli.command else {
            panic!()
        };
        assert_eq!(args, ["--socket", "/tmp/x.sock"]);
    }
}

#[cfg(test)]
mod restart_token_tests {
    use super::restart_token_vars;

    #[test]
    fn a_token_from_the_environment_is_carried_across_a_restart() {
        assert_eq!(
            restart_token_vars("env:CUA_ENV_TOKEN", |_| false),
            vec!["CUA_ENV_TOKEN"]
        );
        // The spellings that override it at start-up follow when they are set.
        assert_eq!(
            restart_token_vars("env:CUA_ENV_TOKEN", |k| k == "CUA_SPACESD_TOKEN"),
            vec!["CUA_ENV_TOKEN", "CUA_SPACESD_TOKEN"]
        );
    }

    #[test]
    fn a_token_from_a_file_or_a_flag_is_left_alone() {
        for source in [
            "file:/run/cua/env-token",
            "flag",
            "none",
            "generated (join)",
        ] {
            assert!(restart_token_vars(source, |_| true).is_empty(), "{source}");
        }
    }
}

#[cfg(all(test, unix))]
mod private_file_tests {
    use std::os::unix::fs::{symlink, PermissionsExt as _};

    use cua_spacesd::write_private_file;

    /// Whatever sits where the temporary file used to go must not be written
    /// through, nor lend its permissions to the secret.
    #[test]
    fn a_planted_temporary_file_does_not_expose_the_secret() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host-policy.json");
        let planted = dir.path().join("host-policy.tmp");
        let mode = || std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;

        std::fs::write(&planted, "").unwrap();
        std::fs::set_permissions(&planted, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_private_file(&path, b"secret").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"secret");
        assert_eq!(mode(), 0o600);

        let victim = dir.path().join("victim");
        std::fs::write(&victim, "precious").unwrap();
        let _ = std::fs::remove_file(&planted);
        symlink(&victim, &planted).unwrap();
        write_private_file(&path, b"secret").unwrap();
        assert_eq!(std::fs::read(&victim).unwrap(), b"precious");
        assert_eq!(mode(), 0o600);
    }

    #[test]
    fn a_failed_write_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("taken");
        std::fs::create_dir(&path).unwrap();
        assert!(write_private_file(&path, b"secret").is_err());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_restart_after_an_upgrade_starts_the_new_binary() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("cua-spacesd");
        let deleted = dir.path().join("cua-spacesd (deleted)");
        assert_eq!(super::restart_exe(deleted.clone()), deleted);
        std::fs::write(&exe, "").unwrap();
        assert_eq!(super::restart_exe(deleted), exe);
        assert_eq!(super::restart_exe(exe.clone()), exe);
    }
}
