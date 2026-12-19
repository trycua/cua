// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Command-line argument definitions (`clap`).

use std::ffi::OsString;

use clap::{Args, Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "cua",
    version,
    about = "Cua Cloud CLI for dedicated macOS environments",
    long_about = "Manage dedicated macOS environments on Cua Cloud (macOS desktops and headless macOS environments).\n\nUnknown subcommands dispatch to cua-<subcmd> plugins found on PATH.",
    allow_external_subcommands = true,
    subcommand_required = true,
    arg_required_else_help = true
)]
pub struct Cli {
    #[command(flatten)]
    pub global: GlobalArgs,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Clone, Args, Default)]
pub struct GlobalArgs {
    /// Organization alias (RFC 1123 lowercase DNS label).
    #[arg(long, env = "CUA_ORG", global = true)]
    pub org: Option<String>,

    /// Emit machine-readable JSON on stdout (NDJSON with --stream).
    #[arg(long, global = true)]
    pub json: bool,

    /// Print only identifiers.
    #[arg(short = 'q', long, global = true)]
    pub quiet: bool,

    /// Override the API base URL (e.g. https://acme.mac.staging.cua.sh).
    #[arg(long, env = "CUA_API_BASE", global = true)]
    pub api_base: Option<String>,

    /// Target the staging environment (https://<org>.mac.staging.cua.sh).
    #[arg(long, global = true)]
    pub staging: bool,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Sign in to Cua Cloud with OIDC.
    Login(LoginArgs),

    /// Create one or more dedicated macOS environments.
    Create(CreateArgs),

    /// List dedicated macOS environments.
    #[command(visible_alias = "list", visible_alias = "ps")]
    Ls(LsArgs),

    /// Fork one or more environments from an image or snapshot.
    Fork(ForkArgs),

    /// Open an interactive terminal in a dedicated macOS environment.
    Ssh(SshArgs),

    /// Run a command inside a dedicated macOS environment.
    Exec(ExecArgs),

    /// Forward a desktop viewer or published port to a local loopback address.
    #[command(visible_alias = "vnc")]
    View(ViewArgs),

    /// Snapshot an environment or commit it as a published image.
    Snapshot(SnapshotArgs),

    /// Delete one or more dedicated macOS environments.
    #[command(visible_alias = "destroy")]
    Rm(RmArgs),

    /// Bridge stdio MCP to Cua Cloud's remote /mcp endpoint, or print client config.
    #[command(alias = "serve-mcp")]
    Mcp(McpArgs),

    /// Dispatch unknown subcommands to legacy forwarding or cua-<subcmd> plugins.
    #[command(external_subcommand)]
    External(Vec<OsString>),
}

#[derive(Debug, Clone, Args)]
pub struct LoginArgs {
    /// Save this organization alias as the default.
    #[arg(long)]
    pub org: Option<String>,

    /// Use RFC 8628 device authorization flow instead of a local loopback callback.
    #[arg(long)]
    pub remote: bool,

    /// Do not attempt to open the system browser automatically.
    #[arg(long)]
    pub no_browser: bool,

    /// Remove stored credentials for the selected environment.
    #[arg(long)]
    pub logout: bool,

    /// Show current sign-in status without contacting the API.
    #[arg(long)]
    pub status: bool,
}

#[derive(Debug, Clone, Args)]
pub struct CreateArgs {
    /// Image handle (defaults to macos-tahoe-desktop).
    pub image: Option<String>,

    /// Number of environments to create (1..=64).
    #[arg(long, default_value_t = 1)]
    pub count: u32,

    /// Optional org-unique name (only valid when --count is 1).
    #[arg(long)]
    pub name: Option<String>,

    /// Name prefix when creating multiple environments (e.g. eval -> eval-1..N).
    #[arg(long)]
    pub name_prefix: Option<String>,

    /// Display mode: desktop or headless.
    #[arg(long, value_parser = ["desktop", "headless"])]
    pub display: Option<String>,

    /// Size preset: s, m, or l.
    #[arg(long, value_parser = ["s", "m", "l"])]
    pub size: Option<String>,

    /// Desktop profile (desktop only): lite, standard, or full.
    #[arg(long, value_parser = ["lite", "standard", "full"])]
    pub desktop_profile: Option<String>,

    /// Network mode: bridge or none.
    #[arg(long, value_parser = ["bridge", "none"])]
    pub network: Option<String>,

    /// Viewer mode (desktop only): novnc or none.
    #[arg(long, value_parser = ["novnc", "none"])]
    pub viewer: Option<String>,

    /// Publish a port (1..=65535, excluding 8006, up to 16 ports, requires bridge network).
    #[arg(short = 'p', long = "port", value_name = "PORT")]
    pub ports: Vec<u16>,

    /// Disk size in GiB (0 uses size default).
    #[arg(long)]
    pub disk_gb: Option<u32>,

    /// CPU cores (converted to milli-CPUs; e.g. 4 or 2.5).
    #[arg(long)]
    pub cpus: Option<f64>,

    /// Memory in MiB.
    #[arg(long)]
    pub memory: Option<u32>,

    /// Delete already-started environments if any item in a batch fails.
    #[arg(long)]
    pub all_or_nothing: bool,

    /// Stream creation events over SSE (valid when --count > 1; incompatible with --idempotency-key).
    #[arg(long)]
    pub stream: bool,

    /// Idempotency key (16..=128 ASCII letters, digits, '_' or '-').
    #[arg(long)]
    pub idempotency_key: Option<String>,
}

#[derive(Debug, Clone, Args)]
pub struct LsArgs {
    /// Filter by display mode: desktop or headless.
    #[arg(long, value_parser = ["desktop", "headless"])]
    pub display: Option<String>,
}

#[derive(Debug, Clone, Args)]
pub struct ForkArgs {
    /// Image or snapshot handle to fork from.
    pub image: String,

    /// Number of environments to start (1..=64).
    #[arg(long)]
    pub count: u32,

    /// Optional name prefix (e.g. eval -> eval-1..N).
    #[arg(long)]
    pub name_prefix: Option<String>,

    /// Display mode: desktop or headless.
    #[arg(long, value_parser = ["desktop", "headless"])]
    pub display: Option<String>,

    /// Size preset: s, m, or l.
    #[arg(long, value_parser = ["s", "m", "l"])]
    pub size: Option<String>,

    /// Desktop profile (desktop only): lite, standard, or full.
    #[arg(long, value_parser = ["lite", "standard", "full"])]
    pub desktop_profile: Option<String>,

    /// Network mode: bridge or none.
    #[arg(long, value_parser = ["bridge", "none"])]
    pub network: Option<String>,

    /// Viewer mode (desktop only): novnc or none.
    #[arg(long, value_parser = ["novnc", "none"])]
    pub viewer: Option<String>,

    /// Delete already-started environments if any item in the batch fails.
    #[arg(long)]
    pub all_or_nothing: bool,

    /// Stream fork events over SSE (incompatible with --idempotency-key).
    #[arg(long)]
    pub stream: bool,

    /// Idempotency key (16..=128 ASCII letters, digits, '_' or '-').
    #[arg(long)]
    pub idempotency_key: Option<String>,
}

#[derive(Debug, Clone, Args)]
pub struct SshArgs {
    /// Environment ID or name.
    pub env: String,

    /// Working directory inside the environment.
    #[arg(long)]
    pub cwd: Option<String>,

    /// Environment variable (KEY=VALUE); repeatable.
    #[arg(long = "env", value_name = "K=V")]
    pub env_vars: Vec<String>,

    /// Disable pseudo-terminal allocation.
    #[arg(short = 'T', long = "no-tty")]
    pub no_tty: bool,

    /// Execution context: headless or desktop.
    #[arg(long, value_parser = ["headless", "desktop"])]
    pub context: Option<String>,

    /// Optional command to run instead of the default login shell.
    #[arg(last = true)]
    pub cmd: Vec<String>,
}

#[derive(Debug, Clone, Args)]
pub struct ExecArgs {
    /// Environment ID or name.
    pub env: String,

    /// Working directory inside the environment.
    #[arg(long)]
    pub cwd: Option<String>,

    /// Environment variable (KEY=VALUE); repeatable.
    #[arg(long = "env", value_name = "K=V")]
    pub env_vars: Vec<String>,

    /// Command timeout in seconds.
    #[arg(long)]
    pub timeout: Option<u64>,

    /// Execution context: headless or desktop.
    #[arg(long, value_parser = ["headless", "desktop"])]
    pub context: Option<String>,

    /// Attach stdin/stdout/stderr over WebSocket (non-TTY).
    #[arg(short = 'i', long = "interactive")]
    pub interactive: bool,

    /// Stream stdout/stderr/exit incrementally over SSE (or WebSocket when -i is also set).
    #[arg(long)]
    pub stream: bool,

    /// Command and arguments to execute.
    #[arg(required = true, last = true)]
    pub cmd: Vec<String>,
}

#[derive(Debug, Clone, Args)]
pub struct ViewArgs {
    /// Environment ID or name.
    pub env: String,

    /// Remote port inside the environment (default 8006 for the desktop viewer).
    #[arg(long, default_value_t = 8006)]
    pub port: u16,

    /// Local address to listen on (must be loopback unless --allow-remote is passed).
    #[arg(long, default_value = "127.0.0.1:0")]
    pub listen: String,

    /// Allow binding to a non-loopback local interface.
    #[arg(long)]
    pub allow_remote: bool,

    /// Do not open the viewer URL in a browser.
    #[arg(long)]
    pub no_open: bool,
}

#[derive(Debug, Clone, Args)]
pub struct SnapshotArgs {
    /// Environment ID or name.
    pub env: String,

    /// Snapshot or published image name.
    pub name: String,

    /// Save a running environment as a published image instead of a snapshot.
    #[arg(long)]
    pub commit: bool,

    /// Number of prewarmed copies to prepare (snapshot only).
    #[arg(long, value_name = "N")]
    pub prewarm: Option<u32>,

    /// Idempotency key (16..=128 ASCII letters, digits, '_' or '-').
    #[arg(long)]
    pub idempotency_key: Option<String>,
}

#[derive(Debug, Clone, Args)]
pub struct RmArgs {
    /// Environment IDs or names to delete.
    pub envs: Vec<String>,

    /// Delete every environment in the organization.
    #[arg(long)]
    pub all: bool,

    /// Skip confirmation prompt for --all.
    #[arg(short = 'y', long)]
    pub yes: bool,
}

#[derive(Debug, Clone, Args)]
pub struct McpArgs {
    /// Pin all driver calls to a specific environment ID or name.
    #[arg(long)]
    pub env: Option<String>,

    /// MCP surface mode: full or driver (driver requires --env).
    #[arg(long, value_parser = ["full", "driver"])]
    pub mode: Option<String>,

    /// Driver tool surface: packed or legacy.
    #[arg(long, value_parser = ["packed", "legacy"])]
    pub surface: Option<String>,

    /// Print an MCP client configuration snippet and exit.
    #[arg(
        long,
        value_name = "CLIENT",
        num_args = 0..=1,
        default_missing_value = "claude",
        value_parser = ["claude", "codex", "cursor"]
    )]
    pub print_config: Option<String>,

    /// Legacy Cua Spaces flag (rejected with migration hint).
    #[arg(long, hide = true, num_args = 0..=1, default_missing_value = "")]
    pub permissions: Option<String>,

    /// Legacy Cua Spaces flag (rejected with migration hint).
    #[arg(long, hide = true, num_args = 0..=1, default_missing_value = "")]
    pub sandbox: Option<String>,

    /// Legacy Cua Spaces flag (rejected with migration hint).
    #[arg(long, hide = true, num_args = 0..=1, default_missing_value = "")]
    pub member: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_version_and_global_flags() {
        let err = Cli::try_parse_from(["cua", "--version"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayVersion);
        assert_eq!(
            err.to_string(),
            format!("cua {}\n", env!("CARGO_PKG_VERSION"))
        );
        assert_eq!(err.to_string(), "cua 1.0.0-preview.1\n");
    }

    #[test]
    fn parses_all_ten_commands_and_aliases() {
        let c = Cli::try_parse_from(["cua", "--org", "acme", "--staging", "--json", "ls"]).unwrap();
        assert_eq!(c.global.org.as_deref(), Some("acme"));
        assert!(c.global.staging);
        assert!(c.global.json);
        assert!(matches!(c.command, Command::Ls(_)));

        assert!(matches!(
            Cli::try_parse_from(["cua", "list", "--display", "desktop"])
                .unwrap()
                .command,
            Command::Ls(_)
        ));
        assert!(matches!(
            Cli::try_parse_from(["cua", "ps"]).unwrap().command,
            Command::Ls(_)
        ));

        let c = Cli::try_parse_from([
            "cua",
            "create",
            "macos-tahoe-desktop",
            "--count",
            "4",
            "--display",
            "desktop",
            "--size",
            "m",
            "--idempotency-key",
            "idem-key-12345678",
        ])
        .unwrap();
        if let Command::Create(args) = c.command {
            assert_eq!(args.image.as_deref(), Some("macos-tahoe-desktop"));
            assert_eq!(args.count, 4);
            assert_eq!(args.display.as_deref(), Some("desktop"));
            assert_eq!(args.idempotency_key.as_deref(), Some("idem-key-12345678"));
        } else {
            panic!("expected create");
        }

        let c = Cli::try_parse_from(["cua", "fork", "snap-1", "--count", "8", "--stream"]).unwrap();
        assert!(matches!(c.command, Command::Fork(f) if f.count == 8 && f.stream));

        let c = Cli::try_parse_from([
            "cua", "ssh", "eval-1", "-T", "--env", "FOO=bar", "--", "uname", "-a",
        ])
        .unwrap();
        assert!(matches!(c.command, Command::Ssh(s) if s.no_tty && s.cmd == ["uname", "-a"]));

        let c = Cli::try_parse_from([
            "cua",
            "exec",
            "eval-1",
            "--stream",
            "--timeout",
            "30",
            "--",
            "echo",
            "hi",
        ])
        .unwrap();
        assert!(matches!(c.command, Command::Exec(e) if e.stream && e.timeout == Some(30)));

        let c = Cli::try_parse_from(["cua", "vnc", "eval-1", "--no-open"]).unwrap();
        assert!(matches!(c.command, Command::View(v) if v.port == 8006 && v.no_open));

        let c = Cli::try_parse_from(["cua", "snapshot", "eval-1", "snap-1", "--commit"]).unwrap();
        assert!(matches!(c.command, Command::Snapshot(s) if s.commit));

        let c = Cli::try_parse_from(["cua", "destroy", "--all", "-y"]).unwrap();
        assert!(matches!(c.command, Command::Rm(r) if r.all && r.yes));

        let c = Cli::try_parse_from(["cua", "login", "--remote", "--no-browser"]).unwrap();
        assert!(matches!(c.command, Command::Login(l) if l.remote && l.no_browser));

        let c = Cli::try_parse_from(["cua", "mcp", "--print-config", "codex"]).unwrap();
        assert!(matches!(
            c.command,
            Command::Mcp(m) if m.print_config.as_deref() == Some("codex")
        ));
    }

    #[test]
    fn parses_legacy_mcp_flags_for_explicit_rejection() {
        for flag in ["--permissions", "--sandbox", "--member"] {
            let bare = Cli::try_parse_from(["cua", "mcp", flag]).unwrap();
            let with_val = Cli::try_parse_from(["cua", "mcp", flag, "foo"]).unwrap();
            for parsed in [bare, with_val] {
                if let Command::Mcp(m) = parsed.command {
                    assert!(m.permissions.is_some() || m.sandbox.is_some() || m.member.is_some());
                } else {
                    panic!("expected mcp");
                }
            }
        }
    }

    #[test]
    fn passes_external_subcommands_verbatim() {
        let c = Cli::try_parse_from(["cua", "driver", "status", "--unknown-flag"]).unwrap();
        if let Command::External(args) = c.command {
            let strs: Vec<_> = args.iter().map(|s| s.to_string_lossy()).collect();
            assert_eq!(strs, vec!["driver", "status", "--unknown-flag"]);
        } else {
            panic!("expected external");
        }
    }
}
