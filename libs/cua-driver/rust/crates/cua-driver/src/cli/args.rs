// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Every command and option. The doc comments are the `--help` text and the
//! generated reference pages (`cua-driver dump-docs`).

use crate::release_channel::ReleaseChannel;
use clap::builder::{PossibleValuesParser, TypedValueParser as _};
use clap::error::{ContextKind, ContextValue};
use clap::{value_parser, Args, Parser, Subcommand};
use cua_driver_core::image_defaults::{ImageDefaults, ImageFormat};
use cua_driver_core::ipc::lanes::LiveGrant as Grant;
use cua_driver_core::policy::{self, Decision, Policy, Rule};
use cursor_overlay::CursorConfig;
use std::path::PathBuf;

/// Cross-platform computer-use automation driver.
#[derive(Debug, Parser)]
#[command(
    name = "cua-driver",
    version,
    disable_help_subcommand = true,
    after_help = "Without a command, cua-driver runs `mcp`. A tool name works as a command: `cua-driver list_apps` is `cua-driver call list_apps`."
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Cmd>,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// Run the stdio MCP server.
    ///
    /// Use apps to select a desktop app and computer to observe and act on it.
    /// When policy permits, browser attaches to the selected or front browser
    /// and returns tabs and page changes. On Windows and Linux, bare
    /// cua-driver mcp owns the runtime until stdin closes. On macOS it connects
    /// to CuaDriver.app to retain the app identity for desktop permissions.
    /// Pass --direct for a process-owned runtime and TCC attribution.
    /// --legacy-mcp, --text-only and embedded hosts serve the full registry.
    #[command(after_help = "\
Examples:
  # Run the stdio MCP server (what MCP clients launch)
  cua-driver mcp
  # Allow window activation and default to JPEG screenshots
  cua-driver mcp --allow-foreground --image-format jpeg --image-quality 75
  # Connect to a daemon on an explicit socket
  cua-driver mcp --socket /tmp/cua-driver.sock")]
    Mcp(McpOptions),

    /// Earlier spelling of `mcp --pid`.
    #[command(hide = true, mut_arg("pid", |pid| pid.required(true)))]
    Live(McpOptions),

    /// Run Cua Driver as a long-running daemon.
    ///
    /// The daemon owns per-process state such as accessibility snapshots,
    /// recording state, and cursor overlay state.
    #[command(after_help = "\
Examples:
  # Run the daemon in the foreground
  cua-driver serve
  # Read a live user policy
  CUA_DRIVER_POLICY_FILE=./policy.json cua-driver serve
  # Run without the agent cursor overlay
  cua-driver serve --no-overlay")]
    Serve(ServeOptions),

    /// Ask the running daemon to exit gracefully.
    #[command(after_help = "Examples:\n  # Ask the running daemon to exit\n  cua-driver stop")]
    Stop {
        #[command(flatten)]
        socket: SocketArg,
        /// Stop only if the daemon's process id is this one.
        #[arg(long, value_name = "PID", value_parser = value_parser!(u32).range(1..))]
        expected_pid: Option<u32>,
    },

    /// Report whether a Cua Driver daemon is running.
    #[command(
        after_help = "Examples:\n  # Check whether the daemon is running\n  cua-driver status"
    )]
    Status {
        #[command(flatten)]
        socket: SocketArg,
        /// Override the pid-file path.
        #[arg(long, value_name = "PATH")]
        pid_file: Option<String>,
    },

    /// List content-free lifecycle summaries for sessions owned by the daemon.
    #[command(
        after_help = "Examples:\n  # List live sessions as JSON\n  cua-driver sessions --json"
    )]
    Sessions {
        #[command(flatten)]
        daemon: DaemonArgs,
        #[command(subcommand)]
        command: Option<SessionsCommand>,
    },

    /// List every registered MCP tool with a one-line description.
    #[command(after_help = "Examples:\n  # List every tool\n  cua-driver list-tools")]
    ListTools,

    /// Print a tool's full description and JSON input schema.
    #[command(
        after_help = "Examples:\n  # Print a tool's description and input schema\n  cua-driver describe click"
    )]
    Describe {
        /// Name of the MCP tool to describe.
        #[arg(value_name = "tool-name")]
        tool: String,
    },

    /// Invoke an MCP tool through the running daemon.
    ///
    /// Requires a Cua Driver daemon. JSON arguments may be passed as a
    /// positional JSON object or through stdin.
    #[command(after_help = "\
Examples:
  # Call a tool with no arguments
  cua-driver call list_apps
  # Read preferred apps without the full inventory
  cua-driver call list_apps '{\"defaults_only\":true}'
  # Open a web URL with the OS default browser
  cua-driver call launch_app '{\"urls\":[\"https://example.org/\"]}'
  # Inspect browser chrome or select a tab by its returned reference
  cua-driver call browser_window_tabs '{\"session\":\"tabs\",\"pid\":844,\"window_id\":10725}'
  cua-driver call select_browser_tab '{\"session\":\"tabs\",\"pid\":844,\"window_id\":10725,\"tab_ref\":\"TAB_REF\"}'
  # Click at window coordinates
  cua-driver call click '{\"pid\":844,\"x\":100,\"y\":200}'
  # Save the screenshot from a tool response
  cua-driver call get_window_state '{\"pid\":844,\"window_id\":10725}' --screenshot-out-file state.png
  # Print a tool's text output instead of its structured JSON
  cua-driver call --text list_windows
  # Read only what changed since an earlier snapshot_id
  cua-driver call get_window_state '{\"pid\":844,\"window_id\":10725,\"since\":\"s0000002a\"}'
  # Return the structured elements instead of the markdown tree
  cua-driver call get_window_state '{\"pid\":844,\"window_id\":10725,\"tree_format\":\"elements\"}'")]
    Call(CallArgs),

    /// Manage live, in-memory runtime grants on a running daemon.
    ///
    /// A live grant belongs to one connected client. Granting requires
    /// an interactive terminal and daemon-enforced confirmation (macOS
    /// LocalAuthentication or a single-use terminal code). Revocation is
    /// deny-only and works without a terminal. Without a subcommand, shows the
    /// active grants.
    #[command(
        after_help = "Examples:\n  # Show active startup and live grants\n  cua-driver grant"
    )]
    Grant {
        #[command(flatten)]
        daemon: DaemonArgs,
        #[command(subcommand)]
        command: Option<GrantCommand>,
    },

    /// Revoke one session, one active grant, or every live authorization scope.
    ///
    /// Revocation is deny-only, works without a terminal, and never accepts an
    /// approval token. Pass exactly one of --session, --grant, or --all.
    #[command(after_help = "\
Examples:
  # Stop and revoke one session
  cua-driver revoke --session 3f9c2a
  # Immediately revoke the active existing-profile grant
  cua-driver revoke --grant existing-profile
  # Stop and revoke every live session and active grant
  cua-driver revoke --all")]
    Revoke(RevokeArgs),

    /// Inspect or request macOS permission grants (macOS only).
    ///
    /// Accessibility and Screen Recording are macOS TCC grants. Without a
    /// subcommand, reports their status.
    #[command(
        args_conflicts_with_subcommands = true,
        after_help = "Examples:\n  # Report Accessibility and Screen Recording status\n  cua-driver permissions"
    )]
    Permissions {
        #[command(flatten)]
        status: PermissionStatusArgs,
        #[command(subcommand)]
        command: Option<PermissionsCommand>,
    },

    /// Control trajectory recording on a running daemon.
    ///
    /// Recording state lives in the daemon and survives client reconnects.
    /// Without a subcommand, prints the current state.
    #[command(
        after_help = "Examples:\n  # Print the current recording state\n  cua-driver recording"
    )]
    Recording {
        #[command(flatten)]
        socket: SocketArg,
        #[command(subcommand)]
        command: Option<RecordingCommand>,
    },

    /// Read or change persistent driver configuration.
    ///
    /// Without a subcommand, prints the full config.
    #[command(after_help = "Examples:\n  # Print the full config\n  cua-driver config")]
    Config {
        #[command(flatten)]
        socket: SocketArg,
        #[command(subcommand)]
        command: Option<ConfigCommand>,
    },

    /// Inspect or change content-free product telemetry.
    ///
    /// Telemetry is on by default. DO_NOT_TRACK=1 and CUA_TELEMETRY=0 also turn
    /// it off.
    #[command(
        after_help = "Examples:\n  # Show the effective telemetry setting\n  cua-driver telemetry status"
    )]
    Telemetry {
        #[command(subcommand)]
        command: TelemetryCommand,
    },

    /// Check for an update and optionally apply it.
    ///
    /// --apply runs the canonical installer script for this platform, pinned to
    /// the version the check found. A Driver that pacman, pip or a host app
    /// installed reports how to update it instead.
    #[command(after_help = "\
Examples:
  # Check and print the install command
  cua-driver update
  # Install the latest release
  cua-driver update --apply")]
    Update {
        /// Download and install the latest release when one is available.
        #[arg(long)]
        apply: bool,
        /// Emit the structured update-state payload.
        #[arg(long)]
        json: bool,
    },

    /// Check whether a newer cua-driver release is available.
    ///
    /// Read-only. Exits non-zero only when the lookup fails and no cached
    /// answer can stand in.
    #[command(after_help = "\
Examples:
  # Check for a newer release
  cua-driver check-update
  # Check now, as JSON
  cua-driver check-update --json --no-cache")]
    CheckUpdate {
        /// Emit a machine-readable JSON payload.
        #[arg(long)]
        json: bool,
        /// Skip the 1-hour on-disk cache and look up the latest release again.
        #[arg(long)]
        no_cache: bool,
    },

    /// Inspect or change the stable/nightly update channel.
    ///
    /// Selection is persistent but never installs by itself; use cua-driver
    /// update --apply after changing it. Without a subcommand, shows the
    /// channels.
    #[command(
        after_help = "Examples:\n  # Show the selected release channel\n  cua-driver channel"
    )]
    Channel {
        /// Emit machine-readable channel state.
        #[arg(long, global = true)]
        json: bool,
        #[command(subcommand)]
        command: Option<ChannelCommand>,
    },

    /// Connect Claude Code, Codex, Cursor and Factory Droid to Cua Driver.
    ///
    /// Registers one server named cua-driver with each agent found (through the
    /// agent's own CLI, or by merging into Cursor's or Droid's mcp.json without
    /// touching other entries) and installs the skill pack. For Droid it also
    /// rates each action tool medium in ~/.factory/settings.json, so `droid exec
    /// --auto medium` runs them. An agent already connected, including under the
    /// older Claude Code name cua-computer-use, is left alone, so it is safe to
    /// run again. An agent whose cua-driver server launches a different Cua
    /// Driver, such as the one inside Cua Spaces, is reported and left as is
    /// unless --replace is given. One agent failing does not stop the others;
    /// the exit code is non-zero only when an agent was found and none could be
    /// connected.
    #[command(after_help = "\
Examples:
  # Connect every agent found on this computer
  cua-driver connect
  # Show what would change for Claude Code
  cua-driver connect claude --dry-run
  # Print the result for each agent as JSON
  cua-driver connect --json
  # Switch agents that use another Cua Driver to this one
  cua-driver connect --replace")]
    Connect(ConnectArgs),

    /// Print the MCP setup for one client and install its skill pack.
    ///
    /// Clients: claude, codex, cursor, antigravity, openclaw, opencode, hermes,
    /// pi, prime-agent, qwen, droid, zcode and deepseek-harness. Without one,
    /// prints a generic mcpServers entry. A named client also gets the
    /// cua-driver skill pack (not qwen, droid or zcode, which have no skills
    /// folder), and one line on stderr says where.
    #[command(after_help = "\
Examples:
  # Print a generic mcpServers entry
  cua-driver mcp-config
  # Print setup for Codex and install its skill pack
  cua-driver mcp-config codex
  # Print setup for Codex only
  cua-driver mcp-config --client codex --no-skills")]
    McpConfig(McpConfigArgs),

    /// Install, update, inspect, or remove the optional agent skill pack.
    ///
    /// Without a subcommand, reports the state of the pack and its links.
    #[command(after_help = "Examples:\n  # Report skill-pack state\n  cua-driver skills")]
    Skills {
        #[command(subcommand)]
        command: Option<SkillsCommand>,
    },

    /// Check permissions, the desktop backend, the daemon and screen capture.
    ///
    /// Exits non-zero when any check is an error. On macOS it also warns about
    /// other copies of CuaDriver.app that macOS can launch instead of the
    /// installed one.
    #[command(after_help = "\
Examples:
  # Run the checks
  cua-driver doctor
  # Emit the report as JSON
  cua-driver doctor --json
  # Make macOS forget extra copies of the app (deletes no files)
  cua-driver doctor --fix")]
    Doctor(DoctorArgs),

    /// Alias of `cua-driver doctor`.
    ///
    /// Runs the same probes with the same exit code. The installers call it as
    /// their last step.
    #[command(after_help = "\
Examples:
  # Run the checks
  cua-driver test
  # Emit the report as JSON
  cua-driver test --json")]
    Test(DoctorArgs),

    /// Alias of `cua-driver doctor`.
    ///
    /// Prints the same report.
    #[command(after_help = "\
Examples:
  # Print the report to paste into an issue
  cua-driver diagnose
  # Emit the report as JSON
  cua-driver diagnose --json")]
    Diagnose(DoctorArgs),

    /// Manage platform-native daemon autostart.
    ///
    /// Windows registers a logon Scheduled Task. macOS and Linux print
    /// manual-recipe guidance.
    #[command(
        after_help = "Examples:\n  # Check the autostart entry\n  cua-driver autostart status"
    )]
    Autostart {
        #[command(subcommand)]
        command: AutostartCommand,
    },

    /// Turn exact KWin window capture and activation on or off (Linux).
    ///
    /// Off by default on every KWin release. The setting is read on every call,
    /// so no restart is needed. Only this command changes it; set_config
    /// cannot. Without a subcommand, shows the setting.
    #[command(
        after_help = "Examples:\n  # Show whether exact KWin window capture is on\n  cua-driver kwin-capture"
    )]
    KwinCapture {
        #[command(subcommand)]
        command: Option<KwinCommand>,
    },

    /// Manage the optional cua-perception worker and parse a local PNG with it.
    ///
    /// parse_visual_regions and perception parse need the worker. The Driver
    /// never downloads it by itself.
    #[command(
        after_help = "Examples:\n  # Install the optional visual parser\n  cua-driver perception install"
    )]
    Perception {
        #[command(subcommand)]
        command: PerceptionCommand,
    },

    /// Emit a stable JSON description of the CLI surface.
    ///
    /// Consumers can use this instead of hardcoding launch arguments such as
    /// the MCP invocation.
    #[command(
        after_help = "Examples:\n  # Print the CLI surface as JSON\n  cua-driver manifest --pretty"
    )]
    Manifest {
        /// Pretty-print JSON.
        #[arg(short, long)]
        pretty: bool,
    },

    /// Output machine-readable CLI and MCP documentation JSON.
    ///
    /// Used by the docs generator to keep reference pages in sync with the
    /// binary.
    #[command(
        after_help = "Examples:\n  # Print the CLI documentation JSON\n  cua-driver dump-docs --type cli --pretty"
    )]
    DumpDocs {
        /// Which docs to emit.
        #[arg(long = "type", value_name = "TYPE", default_value = "all", value_parser = ["all", "cli", "mcp"])]
        kind: String,
        /// Pretty-print JSON.
        #[arg(short, long)]
        pretty: bool,
    },

    /// Print the version.
    #[command(after_help = "Examples:\n  # Print the version\n  cua-driver version")]
    Version,

    /// Shorthand for `call <tool>`.
    #[command(external_subcommand)]
    Tool(Vec<String>),
}

/// Parse the words after a bare tool name as `call` does.
pub fn shorthand_call(words: Vec<String>) -> Result<CallArgs, clap::Error> {
    #[derive(Parser)]
    #[command(name = "cua-driver call")]
    struct Shorthand {
        #[command(flatten)]
        call: CallArgs,
    }
    Shorthand::try_parse_from(std::iter::once("cua-driver call".to_owned()).chain(words))
        .map(|shorthand| shorthand.call)
}

#[derive(Debug, Args)]
pub struct SocketArg {
    /// Override the daemon socket or named-pipe path.
    #[arg(long, global = true, value_name = "PATH")]
    pub socket: Option<String>,
}

impl SocketArg {
    pub fn path(&self) -> String {
        self.socket
            .clone()
            .unwrap_or_else(crate::serve::default_socket_path)
    }
}

#[derive(Debug, Args)]
pub struct DaemonArgs {
    #[command(flatten)]
    pub socket: SocketArg,
    /// Emit machine-readable JSON output.
    #[arg(long, global = true)]
    pub json: bool,
}

/// Options `serve` and `mcp` share for a host app's embedded service.
#[derive(Debug, Default, Args)]
pub struct EmbeddingArgs {
    /// Run embedded in a host app: inherit its permission grants, and never
    /// prompt or relaunch. MCP then needs --direct, or the host's service
    /// through --socket. Also CUA_DRIVER_EMBEDDED=1.
    #[arg(long)]
    pub embedded: bool,
    /// Host bundle id label echoed in check_permissions output (embedded mode).
    #[arg(long, value_name = "ID")]
    pub host_bundle_id: Option<String>,
}

impl EmbeddingArgs {
    /// Every consumer reads the core helpers, and child processes inherit the
    /// mode, so these go through the environment.
    fn export(&self) {
        if self.embedded {
            std::env::set_var(cua_driver_core::EMBEDDED_ENV, "1");
        }
        if let Some(id) = &self.host_bundle_id {
            std::env::set_var(cua_driver_core::HOST_BUNDLE_ID_ENV, id);
        }
    }
}

/// Agent-cursor options, for a process that owns a runtime.
#[derive(Debug, Default, Args)]
pub struct CursorArgs {
    /// Disable the agent cursor overlay for this runtime.
    #[arg(long)]
    pub no_overlay: bool,
    /// How long an idle agent cursor stays visible, in milliseconds. 0 never
    /// hides it.
    #[arg(long, value_name = "MS", allow_negative_numbers = true)]
    pub idle_hide_ms: Option<f64>,
    /// on moves the agent cursor without gliding; auto and off glide.
    #[arg(long, value_name = "MODE", value_parser = ["auto", "on", "off"])]
    pub cursor_reduced_motion: Option<String>,
}

impl CursorArgs {
    /// These options over the user's saved cursor settings.
    pub fn config(&self) -> CursorConfig {
        cursor_overlay::settings::load();
        let mut config = CursorConfig {
            enabled: !self.no_overlay,
            reduced_motion: self.cursor_reduced_motion.as_deref() == Some("on"),
            ..CursorConfig::default()
        };
        if let Some(ms) = self.idle_hide_ms.filter(|ms| ms.is_finite() && *ms >= 0.0) {
            config.idle_hide_ms = ms;
        }
        config
    }
}

#[derive(Debug, Default, Args)]
pub struct McpOptions {
    /// Connect to a daemon on this socket or named pipe.
    #[arg(long, value_name = "PATH")]
    pub socket: Option<String>,
    /// Own the runtime in this MCP process. On macOS, desktop permissions then
    /// attach to the process that launched it.
    #[arg(long, conflicts_with = "socket")]
    pub direct: bool,
    /// Pre-authorize a residual standard-mode boundary for a newly launched
    /// runtime. Repeatable; supported value: existing-profile.
    #[arg(long = "grant", value_name = "GRANT")]
    pub grants: Vec<String>,
    /// Never send image content to this MCP client: request tools without
    /// screenshots and replace any remaining image block with a text note.
    #[arg(long)]
    pub text_only: bool,
    /// List the full registry, including the individual browser tools.
    #[arg(long)]
    pub legacy_mcp: bool,
    /// Serve only the live computer tool, locked to this process. Owns its
    /// runtime on every platform.
    #[arg(
        long,
        value_parser = value_parser!(u32).range(1..=i32::MAX as i64),
        conflicts_with_all = ["socket", "text_only", "legacy_mcp", "embedded", "grants", "allow_foreground"],
    )]
    pub pid: Option<u32>,
    /// Earlier spelling of the packed surface in a runtime this process owns.
    #[arg(long = "live", hide = true, conflicts_with_all = ["socket", "text_only", "legacy_mcp", "embedded"])]
    pub explicit_live: bool,
    /// Allow explicit app focus, foreground input and screen crops, in a
    /// runtime this process owns. Default delivery is background.
    #[arg(long, conflicts_with_all = ["socket", "text_only", "legacy_mcp", "embedded"])]
    pub foreground: bool,
    /// Allow apps focus, browser targeting and DevTools setup to bring windows
    /// forward. Computer input stays in the background.
    #[arg(long, conflicts_with_all = ["text_only", "legacy_mcp", "embedded"])]
    pub allow_foreground: bool,
    /// Default screenshot format for computer and browser. Overrides
    /// image.format for this connection.
    #[arg(
        long,
        value_name = "FORMAT",
        value_parser = PossibleValuesParser::new(["png", "jpeg"]).try_map(ImageFormat::try_from),
        conflicts_with_all = ["text_only", "legacy_mcp", "embedded"],
    )]
    pub image_format: Option<ImageFormat>,
    /// Default JPEG quality (1 to 95). Overrides image.quality for this
    /// connection.
    #[arg(
        long,
        value_name = "QUALITY",
        value_parser = value_parser!(u8).range(1..=cua_driver_core::image_utils::MAX_JPEG_QUALITY as i64),
        conflicts_with_all = ["text_only", "legacy_mcp", "embedded"],
    )]
    pub image_quality: Option<u8>,
    #[command(flatten)]
    pub embedding: EmbeddingArgs,
    #[command(flatten)]
    pub cursor: CursorArgs,
}

impl McpOptions {
    pub(super) fn export_environment(&self) {
        self.embedding.export();
    }

    /// The packed-surface session these options ask for, or `None` when they
    /// leave the choice of surface open.
    pub fn live(&self) -> Option<Grant> {
        let grant = Grant {
            pid: self.pid,
            foreground: self.foreground,
            allow_foreground: self.allow_foreground,
            image: ImageDefaults {
                format: self.image_format,
                quality: self.image_quality,
            },
        };
        (self.explicit_live || grant != Grant::default()).then_some(grant)
    }

    /// Foreground input and `--live` need a runtime in this process.
    pub fn owns_runtime(&self) -> bool {
        self.direct || self.foreground || self.explicit_live
    }

    pub(super) fn foreground_direct_warning(&self, macos: bool) -> Option<&'static str> {
        (macos && self.foreground && !self.direct && !self.explicit_live && self.pid.is_none()).then_some(
            "cua-driver mcp: --foreground forces a direct runtime on macOS (TCC permissions attach \
             to this host process instead of CuaDriver.app). Use --allow-foreground instead for \
             daemon-backed prompt focus with CuaDriver.app TCC attribution, or pass --direct \
             explicitly to silence this warning.",
        )
    }
}

/// Trusted daemon start-up inputs.
#[derive(Debug, Default, Args)]
pub struct ServeOptions {
    /// Override the daemon socket or named-pipe path.
    #[arg(long, value_name = "PATH")]
    pub socket: Option<String>,
    /// Override the pid-file path.
    #[arg(long, value_name = "PATH")]
    pub pid_file: Option<String>,
    /// Compatibility setting for older launchers. Accepts standard, bounded, or unrestricted.
    #[arg(long, value_name = "MODE")]
    pub permission_mode: Option<String>,
    /// Acknowledge an older unrestricted launch. Managed and user policy still apply.
    #[arg(long)]
    pub dangerously_bypass_approvals: bool,
    /// Path to a flat policy or a legacy tool list. Required for bounded launches.
    #[arg(long, value_name = "PATH")]
    pub capability_manifest: Option<String>,
    /// Trusted-launcher confirmation that the exact capability manifest was
    /// reviewed.
    #[arg(long)]
    pub approve_capability_manifest: bool,
    /// Grant existing-profile access to each new client at startup.
    #[arg(long = "grant", value_name = "GRANT")]
    pub grants: Vec<String>,
    /// Skip the macOS first-launch permissions gate.
    #[arg(long)]
    pub no_permissions_gate: bool,
    /// Refuse scripting actions without granted macOS Automation consent.
    #[arg(long)]
    pub no_automation_prompts: bool,
    /// Exit when stdin closes, so the daemon never outlives its embedding host.
    #[arg(long, hide = true)]
    pub parent_liveness_stdio: bool,
    #[command(flatten)]
    pub embedding: EmbeddingArgs,
    #[command(flatten)]
    pub cursor: CursorArgs,
}

impl ServeOptions {
    pub(super) fn export_environment(&self) {
        self.embedding.export();
        // The core helper also requires embedded mode.
        if self.parent_liveness_stdio {
            std::env::set_var(cua_driver_core::PARENT_LIVENESS_STDIN_ENV, "1");
        }
    }
    /// Compile older launcher flags once, before creating a runtime.
    pub fn launch_policy(&self) -> anyhow::Result<(Option<Policy>, bool)> {
        use anyhow::{bail, ensure};
        use std::env::var;
        let arg = |v: &Option<String>, key| v.clone().or_else(|| var(key).ok());
        let flag = |key| matches!(var(key).as_deref(), Ok("1" | "true" | "on" | "yes"));
        let bypass =
            self.dangerously_bypass_approvals || flag("CUA_DRIVER_DANGEROUSLY_BYPASS_APPROVALS");
        let approved =
            self.approve_capability_manifest || flag("CUA_DRIVER_CAPABILITY_MANIFEST_APPROVED");
        let path = arg(
            &self.capability_manifest,
            "CUA_DRIVER_CAPABILITY_MANIFEST_FILE",
        );
        let mode = arg(&self.permission_mode, "CUA_DRIVER_PERMISSION_MODE");
        let mode = mode
            .as_deref()
            .unwrap_or(if bypass { "unrestricted" } else { "standard" });
        match mode {
            "unrestricted" => {
                ensure!(bypass, "unrestricted requires --dangerously-bypass-approvals");
                ensure!(!flag("CUA_DRIVER_DISABLE_UNRESTRICTED"), "unrestricted is disabled by managed startup configuration");
            }
            "standard" | "bounded" => ensure!(!bypass, "--dangerously-bypass-approvals cannot be combined with a non-unrestricted --permission-mode"),
            _ => bail!("unknown permission mode {mode}"),
        }
        let policy = match (path.as_deref(), approved) {
            (Some(path), true) => Some(read_policy(path, mode)?),
            (None, false) if mode != "bounded" => None,
            (Some(_), false) => bail!("this launch requires --approve-capability-manifest"),
            _ => bail!("this launch requires --capability-manifest"),
        };
        for grant in &self.grants {
            policy::normalize_launch_grant(grant).map_err(anyhow::Error::msg)?;
        }
        policy::validate_configured_policy()?;
        Ok((policy, bypass || !self.grants.is_empty()))
    }
}

/// Only plain tool lists have a lossless translation. Never discard a
/// resource restriction from an older document.
fn read_policy(path: &str, mode: &str) -> anyhow::Result<Policy> {
    use anyhow::{ensure, Context, Error};
    let text = std::fs::read_to_string(path)?;
    // YAML mappings reject duplicate keys before conversion to JSON.
    let mut doc = serde_json::to_value(serde_yaml_ng::from_str::<serde_yaml_ng::Value>(&text)?)?;
    let map = doc.as_object_mut().context("expected a policy document")?;
    let mut policy = Policy::default();
    if map.contains_key("rules") {
        policy = Policy::parse(&text).map_err(Error::msg)?;
    } else {
        let version = map.remove("version").and_then(|v| v.as_u64());
        match (version, map.remove("mode")) {
            (Some(1 | 2), Some(v)) if mode == "bounded" && v == mode => {}
            (Some(3), None) => {}
            _ => anyhow::bail!("unsupported capability manifest version or mode"),
        }
        ensure!(
            map.remove("resources")
                .is_none_or(|v| v == serde_json::json!({})),
            "translate resource selectors to flat policy constraints"
        );
        for (key, decision) in [
            ("deny", Decision::Deny),
            ("ask", Decision::Ask),
            ("allow", Decision::Allow),
        ] {
            let Some(mut list) = map.remove(key) else {
                continue;
            };
            if let Some(section) = list.as_object_mut() {
                ensure!(section.len() == 1, "expected only tools in {key}");
                list = section.remove("tools").context("expected a tools list")?;
            }
            for tool in serde_json::from_value::<Vec<String>>(list)? {
                ensure!(
                    !tool.trim().is_empty() && tool != "*",
                    "expected a tool name"
                );
                policy.rules.push(Rule::new(tool, decision));
            }
        }
        let mut seconds = |key| -> anyhow::Result<_> {
            map.remove(key)
                .map(|v| {
                    let raw = v.as_str().context("expected a duration")?;
                    Ok(policy::parse_grant_ttl(raw).map_err(Error::msg)?.as_secs())
                })
                .transpose()
        };
        policy.ttl = seconds("expires_after")?;
        policy.idle_timeout = seconds("idle_timeout")?;
        ensure!(map.is_empty(), "unsupported capability manifest fields");
        ensure!(
            policy
                .idle_timeout
                .zip(policy.ttl)
                .is_none_or(|(i, t)| i <= t),
            "invalid manifest lifetime"
        );
    }
    if mode == "bounded" && (policy.ttl.is_none() || policy.idle_timeout.is_none()) {
        anyhow::bail!("bounded requires capability manifest expires_after and idle_timeout")
    }
    Ok(policy)
}

/// Where a `serve` authorization option passed to `mcp` belongs. `mcp` cannot
/// change the mode of a daemon, so it refuses them.
pub(super) fn serve_only_hint(error: &clap::Error) -> Option<&'static str> {
    const SERVE_ONLY: [&str; 6] = [
        "--permission-mode",
        "--capability-manifest",
        "--approve-capability-manifest",
        "--dangerously-bypass-approvals",
        "--no-permissions-gate",
        "--no-automation-prompts",
    ];
    let Some(ContextValue::String(option)) = error.get(ContextKind::InvalidArg) else {
        return None;
    };
    SERVE_ONLY.contains(&option.as_str()).then_some(
        "Authorization options belong to `cua-driver serve`: start a configured daemon and connect with `cua-driver mcp --socket <path>`. For direct MCP, use CUA_DRIVER_PERMISSION_MODE and the related CUA_DRIVER_* environment variables.",
    )
}

#[derive(Debug, Args)]
pub struct CallArgs {
    /// Name of the MCP tool to invoke.
    #[arg(value_name = "tool-name")]
    pub tool: String,
    /// JSON object for the tool input schema. If omitted, stdin is read when
    /// piped.
    #[arg(id = "json-args", value_name = "json-args")]
    pub json: Option<String>,
    /// Write the first image content block from the response to this path.
    #[arg(long, value_name = "PATH")]
    pub screenshot_out_file: Option<PathBuf>,
    /// Print the result's text content instead of its structured JSON.
    #[arg(long)]
    pub text: bool,
    #[command(flatten)]
    pub socket: SocketArg,
}

#[derive(Debug, Args)]
#[group(skip)]
pub struct RevokeArgs {
    /// Exact session id to stop and revoke.
    #[arg(long, value_name = "ID", group = "target", required_unless_present_any = ["grant", "all"])]
    pub session: Option<String>,
    /// Active grant name to revoke (for example existing-profile).
    #[arg(long, group = "target")]
    pub grant: Option<String>,
    /// Stop and revoke every live session and active grant.
    #[arg(long, group = "target")]
    pub all: bool,
    /// With --grant, revoke only this Chromium browser from a scoped grant.
    /// Repeat for several.
    #[arg(long, requires = "grant", conflicts_with_all = ["session", "all"])]
    pub browser: Vec<String>,
    #[command(flatten)]
    pub daemon: DaemonArgs,
}

#[derive(Debug, Default, Subcommand)]
pub enum ChannelCommand {
    /// Show the selected and current release channels. The default subcommand.
    #[default]
    #[command(
        visible_alias = "show",
        after_help = "Examples:\n  # Show the channels as JSON\n  cua-driver channel status --json"
    )]
    Status,
    /// Save stable or nightly as the update channel.
    #[command(
        after_help = "Examples:\n  # Follow nightly builds (then run update --apply)\n  cua-driver channel set nightly"
    )]
    Set {
        /// Release channel.
        #[arg(
            value_name = "channel",
            value_parser = PossibleValuesParser::new(["stable", "nightly"])
                .try_map(|name| name.parse::<ReleaseChannel>()),
        )]
        channel: ReleaseChannel,
    },
}

#[derive(Debug, Args)]
pub struct ConnectArgs {
    /// Connect only these agents (claude, codex, cursor or droid). Default:
    /// every agent found.
    #[arg(value_name = "clients")]
    pub clients: Vec<String>,
    /// Same as naming the agent. Repeat for several.
    #[arg(long = "client", value_name = "CLIENT")]
    pub client: Vec<String>,
    /// Show what would be connected without changing anything.
    #[arg(long)]
    pub dry_run: bool,
    /// Switch an agent that uses another Cua Driver, such as the one inside Cua
    /// Spaces, to this one.
    #[arg(long)]
    pub replace: bool,
    /// Emit machine-readable output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct McpConfigArgs {
    /// Client to print configuration for.
    #[arg(value_name = "client")]
    pub name: Option<String>,
    /// Same as naming the client.
    #[arg(long, value_name = "CLIENT", conflicts_with = "name")]
    pub client: Option<String>,
    /// Do not install the cua-driver skill pack for the client.
    #[arg(long)]
    pub no_skills: bool,
}

/// Where the skill pack comes from and how much of it to keep.
#[derive(Debug, Args)]
pub struct SkillsFetchArgs {
    /// Fetch from the main branch instead of the tagged release.
    #[arg(long, value_name = "BRANCH", value_parser = ["main"])]
    pub from: Option<String>,
    /// Keep platform-specific skill files for every platform.
    #[arg(long)]
    pub all_platforms: bool,
    /// Replace plain copies of the skill pack in agent folders with links, so
    /// they receive updates. Each copy is moved to a backup folder first.
    #[arg(long, alias = "migrate-copies")]
    pub replace_copies: bool,
}

#[derive(Debug, Default, Subcommand)]
pub enum SkillsCommand {
    /// Fetch the versioned skill pack and link detected agents.
    #[command(after_help = "\
Examples:
  # Install the skill pack and link detected agents
  cua-driver skills install
  # Install the latest skill pack from main
  cua-driver skills install --from main")]
    Install {
        #[command(flatten)]
        fetch: SkillsFetchArgs,
        /// Re-fetch the skill pack even when a local copy exists.
        #[arg(long)]
        force: bool,
    },
    /// Refresh the local skill pack and links.
    #[command(
        after_help = "Examples:\n  # Refresh the skill pack and links\n  cua-driver skills update\n  # Also turn old plain copies in agent folders into links\n  cua-driver skills update --replace-copies"
    )]
    Update(SkillsFetchArgs),
    /// Remove agent skill links.
    #[command(
        after_help = "Examples:\n  # Remove the links and the local copy\n  cua-driver skills uninstall --all"
    )]
    Uninstall {
        /// Also delete the local skill-pack copy.
        #[arg(long)]
        all: bool,
    },
    /// Report local skill-pack and per-agent link state. The default subcommand.
    #[default]
    #[command(
        after_help = "Examples:\n  # Report skill-pack and link state\n  cua-driver skills status"
    )]
    Status,
    /// Print the local skill-pack path.
    #[command(after_help = "Examples:\n  # Print the skill-pack path\n  cua-driver skills path")]
    Path,
}

#[derive(Debug, Default, Subcommand)]
pub enum SessionsCommand {
    /// List live sessions. The default subcommand.
    #[default]
    #[command(after_help = "Examples:\n  # List live sessions\n  cua-driver sessions list")]
    List,
}

#[derive(Debug, Default, Subcommand)]
pub enum GrantCommand {
    /// Show active startup and live grants. The default subcommand.
    #[default]
    #[command(
        after_help = "Examples:\n  # Show the grants as JSON\n  cua-driver grant status --json"
    )]
    Status,
    /// Grant attachment to existing logged-in Chromium browser profiles.
    ///
    /// Requires an interactive terminal (stdin and stderr must be a TTY) and
    /// daemon-enforced confirmation. All policy rules still apply.
    #[command(after_help = "\
Examples:
  # Grant Chrome for 30 minutes
  cua-driver grant existing-profile --browser chrome --ttl 30m
  # Grant every Chromium browser to the connected client
  cua-driver grant existing-profile")]
    ExistingProfile {
        /// Chromium browser to grant (chrome, chromium, edge, brave, arc,
        /// helium, vivaldi, opera, dia, or all). Repeat for several.
        #[arg(long)]
        browser: Vec<String>,
        /// Optional expiry between 1s and 24h (for example 30m or 2h). Omit to
        /// keep the grant until revocation, policy replacement or disconnect.
        #[arg(long, value_name = "DURATION")]
        ttl: Option<String>,
    },
    /// Immediately revoke an active grant and close the connections it backs.
    ///
    /// Deny-only, unprompted, and works without a terminal. To revoke one
    /// browser when an 'all' grant is active, revoke the whole grant first and
    /// re-grant specific browsers.
    #[command(after_help = "\
Examples:
  # Revoke the active existing-profile grant
  cua-driver grant revoke existing-profile
  # Revoke Chrome from a scoped grant
  cua-driver grant revoke existing-profile --browser chrome")]
    Revoke {
        /// Grant name to revoke (for example existing-profile).
        #[arg(value_name = "grant")]
        grant: String,
        /// Revoke only this Chromium browser from a scoped grant. Repeat for
        /// several.
        #[arg(long)]
        browser: Vec<String>,
    },
}

#[derive(Debug, Args)]
pub struct PermissionStatusArgs {
    /// Query this daemon socket or named pipe instead of the default.
    #[arg(long, value_name = "PATH")]
    pub socket: Option<String>,
    /// Emit machine-readable output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Subcommand)]
pub enum PermissionsCommand {
    /// Show whether Cua Driver can use your mouse and keyboard and see your screen.
    ///
    /// Reports Accessibility and Screen Recording, read-only and without
    /// prompts. The default subcommand.
    #[command(
        after_help = "Examples:\n  # Report the grants as JSON\n  cua-driver permissions status --json"
    )]
    Status(PermissionStatusArgs),
    /// Walk through both switches one at a time, then confirm with a test screenshot.
    #[command(
        after_help = "Examples:\n  # Request the grants for CuaDriver.app\n  cua-driver permissions grant"
    )]
    Grant,
    /// Approve the permission prompts through the Mac's Screen Sharing (VNC) server, for a Mac nobody is sitting at.
    ///
    /// Only with the owner's authorization; see the macOS permissions
    /// reference. Screen Sharing input does not depend on Cua Driver's own
    /// permissions, so this works before they are granted, from this Mac or
    /// another computer. Run `permissions grant` on the Mac to raise the
    /// prompts, approve each one from screenshots, then check with
    /// `permissions status`.
    ///
    /// Credentials come only from the environment: CUA_VNC_USER and
    /// CUA_VNC_PASSWORD for a macOS account, or CUA_VNC_PASSWORD alone for a
    /// VNC password. Each click and typed variable is logged to $CUA_VNC_LOG,
    /// default ~/.cache/cua-driver/vnc-approvals.log, before it is sent; an
    /// unwritable log stops it.
    ///
    /// VNC encrypts only the macOS account credentials, not the session:
    /// screenshots and typed text cross the network in the clear. Reach a
    /// remote Mac through an SSH tunnel or a network you trust.
    #[command(
        after_help = "Examples:\n  # Save the screen of $CUA_VNC_SERVER\n  cua-driver permissions vnc shot screen.png"
    )]
    Vnc {
        /// The Mac's Screen Sharing server, host[:port]. Default
        /// $CUA_VNC_SERVER, port 5900.
        #[arg(long, global = true, value_name = "HOST")]
        server: Option<String>,
        #[command(subcommand)]
        command: VncCommand,
    },
}

#[derive(Debug, Subcommand)]
pub enum VncCommand {
    /// Save a PNG of the whole screen, readable only by you.
    #[command(
        after_help = "Examples:\n  # Save the remote Mac's screen\n  cua-driver permissions vnc shot screen.png --server mac.local"
    )]
    Shot {
        /// PNG path to write.
        #[arg(value_name = "out")]
        out: PathBuf,
    },
    /// Click at a pixel of the screenshot and log what the click approves.
    #[command(
        after_help = "Examples:\n  # Turn on a switch and log it\n  cua-driver permissions vnc click 640 412 --label \"CuaDriver: Accessibility\""
    )]
    Click {
        /// Pixel column in the screenshot.
        #[arg(value_name = "x")]
        x: u16,
        /// Pixel row in the screenshot.
        #[arg(value_name = "y")]
        y: u16,
        /// What the click approves, such as 'CuaDriver: Accessibility'.
        #[arg(long, value_name = "TEXT", value_parser = not_blank)]
        label: String,
    },
    /// Type the value of an environment variable, then press Return.
    ///
    /// The value is never printed or logged.
    #[command(
        after_help = "Examples:\n  # Type a password the owner gave you\n  cua-driver permissions vnc type-env VM_PASSWORD"
    )]
    TypeEnv {
        /// Environment variable that holds the text.
        #[arg(value_name = "name")]
        name: String,
    },
}

fn not_blank(text: &str) -> Result<String, &'static str> {
    let named = !text.trim().is_empty();
    named.then(|| text.to_owned()).ok_or("name the prompt")
}

#[derive(Debug, Default, Subcommand)]
pub enum RecordingCommand {
    /// Start trajectory recording to a directory.
    #[command(after_help = "\
Examples:
  # Record turns into a directory
  cua-driver recording start ~/cua-trajectories/demo1
  # Also record recording.mp4 for `recording render`
  cua-driver recording start ~/cua-trajectories/demo1 --video")]
    Start {
        /// Directory to write turn folders into.
        #[arg(value_name = "output-dir")]
        output_dir: String,
        /// Also record the screen to recording.mp4, which `recording render`
        /// reads.
        #[arg(long)]
        video: bool,
    },
    /// Stop trajectory recording.
    #[command(after_help = "Examples:\n  # Stop recording\n  cua-driver recording stop")]
    Stop,
    /// Print the current recording state. The default subcommand.
    #[default]
    #[command(
        after_help = "Examples:\n  # Print the recording state\n  cua-driver recording status"
    )]
    Status,
    /// Render a recorded trajectory directory to an MP4. Needs no daemon.
    #[command(
        after_help = "Examples:\n  # Render a recorded trajectory to MP4\n  cua-driver recording render ~/cua-trajectories/demo1 demo1.mp4"
    )]
    Render(RenderArgs),
}

#[derive(Debug, Args)]
pub struct RenderArgs {
    /// Trajectory directory containing recorded turn folders.
    #[arg(value_name = "input-dir")]
    pub input_dir: PathBuf,
    /// Output MP4 path.
    #[arg(value_name = "out-mp4")]
    pub out_mp4: PathBuf,
    /// Scale factor for rendered frames.
    #[arg(long, default_value_t = 2.0)]
    pub scale: f64,
    /// Disable cursor/action zoom effects in the rendered video.
    #[arg(long)]
    pub no_zoom: bool,
    /// Play each recorded action and the 1.5 s after it at real speed, and
    /// squeeze each idle stretch between actions into 0.6 s labelled with its
    /// real length.
    #[arg(long)]
    pub fast_forward: bool,
}

#[derive(Debug, Default, Subcommand)]
pub enum ConfigCommand {
    /// Print the full config. The default subcommand.
    #[default]
    #[command(after_help = "Examples:\n  # Print the full config\n  cua-driver config show")]
    Show,
    /// Print one config key.
    #[command(
        after_help = "Examples:\n  # Print one key\n  cua-driver config get max_image_dimension"
    )]
    Get {
        /// Config key to read.
        #[arg(value_name = "key")]
        key: String,
    },
    /// Set one config key.
    ///
    /// New packed MCP sessions use image.format (png or jpeg) and image.quality
    /// (1 to 95) for screenshots. Use default to restore png or JPEG quality
    /// 85. Session flags override saved settings and explicit tool arguments
    /// take precedence. cursor.badges (minimal, verbose, off) sets the agent
    /// cursor badge for every cursor at once; minimal is the default.
    /// get_window_state.max_elements and get_window_state.max_depth save the
    /// node budget and depth cap for get_window_state reads that omit them and
    /// pass no query or full_output; each is bounded by the platform walk cap
    /// (max_elements 2000 on macOS, 5000 on Windows and Linux; max_depth 25 on
    /// macOS and Windows, uncapped on Linux), and 0 or default clears it.
    /// get_window_state.timeout_ms saves the tree walk budget (100 to 120000
    /// ms) for every read that omits timeout_ms, including run_steps observe.
    /// Use 0 or default to restore 1000 ms (2000 on the first Linux read, 4000
    /// for Chromium/Electron).
    #[command(after_help = "\
Examples:
  # Default to JPEG screenshots in new packed MCP sessions
  cua-driver config set image.format jpeg
  # Set the default JPEG quality
  cua-driver config set image.quality 75
  # Downscale screenshots to at most 1568 px
  cua-driver config set max_image_dimension 1568
  # Always show the session name under the agent cursor
  cua-driver config set cursor.badges verbose
  # Walk up to 2000 nodes when a read omits max_elements
  cua-driver config set get_window_state.max_elements 2000")]
    Set {
        /// Config key to write.
        #[arg(value_name = "key")]
        key: String,
        /// Value to store.
        #[arg(value_name = "value", allow_negative_numbers = true)]
        value: String,
    },
    /// Reset config to defaults.
    #[command(after_help = "Examples:\n  # Restore the defaults\n  cua-driver config reset")]
    Reset,
}

#[derive(Debug, Args)]
pub struct DoctorArgs {
    /// Emit the report as JSON.
    #[arg(long)]
    pub json: bool,
    /// On macOS, make LaunchServices forget every other copy of
    /// CuaDriver.app. No files are deleted.
    #[arg(long)]
    pub fix: bool,
}

#[derive(Debug, Subcommand)]
pub enum TelemetryCommand {
    /// Persistently enable telemetry.
    #[command(after_help = "Examples:\n  # Enable telemetry\n  cua-driver telemetry enable")]
    Enable,
    /// Persistently disable every telemetry request. Keeps the installation ID.
    #[command(
        after_help = "Examples:\n  # Disable every telemetry request\n  cua-driver telemetry disable"
    )]
    Disable,
    /// Show the effective setting and where it comes from.
    #[command(
        after_help = "Examples:\n  # Show the setting as JSON\n  cua-driver telemetry status --json"
    )]
    Status {
        /// Emit JSON.
        #[arg(long)]
        json: bool,
    },
    /// Print a sample of an event. Sends nothing.
    ///
    /// The sample has the properties the event carries, with fixed example
    /// values and no installation ID. Most of these are only ever counted in
    /// cua_driver_daily_summary.
    #[command(
        after_help = "Examples:\n  # See what the daily summary contains\n  cua-driver telemetry inspect cua_driver_daily_summary"
    )]
    Inspect {
        /// Event name.
        #[arg(value_parser = clap::builder::PossibleValuesParser::new(crate::telemetry::EVENTS))]
        event: String,
        /// Emit JSON. The output is always JSON.
        #[arg(long)]
        json: bool,
    },
    /// Erase the installation ID and event markers. Keeps the preference.
    #[command(
        after_help = "Examples:\n  # Erase the installation ID\n  cua-driver telemetry reset-id"
    )]
    ResetId,
    /// Record an installed release. Run by the installers.
    #[command(hide = true)]
    InstallEvent,
}

#[derive(Debug, Subcommand)]
pub enum AutostartCommand {
    /// Register the autostart entry.
    #[command(
        after_help = "Examples:\n  # Start the daemon at every logon\n  cua-driver autostart enable"
    )]
    Enable {
        /// Report a denied registration instead of elevating once more.
        #[arg(long, hide = true)]
        elevated: bool,
    },
    /// Remove the autostart entry.
    #[command(
        after_help = "Examples:\n  # Remove the autostart entry\n  cua-driver autostart disable"
    )]
    Disable,
    /// Print whether autostart is registered and running.
    ///
    /// Prints not-registered only when Task Scheduler reports that the task
    /// does not exist. If the task cannot be inspected, exits non-zero with
    /// permission-denied or unknown and the original diagnostic.
    #[command(
        after_help = "Examples:\n  # Check the autostart entry\n  cua-driver autostart status"
    )]
    Status,
    /// Start the autostart entry now without logging on again.
    #[command(after_help = "Examples:\n  # Start the entry now\n  cua-driver autostart kick")]
    Kick,
}

#[derive(Debug, Default, Subcommand)]
pub enum KwinCommand {
    /// Show the setting, the desktop entry and the Cua KWin helper. The default subcommand.
    #[default]
    #[command(after_help = "Examples:\n  # Show the setting\n  cua-driver kwin-capture status")]
    Status,
    /// Turn it on; on KWin 6.7 and older also write the desktop entry KWin checks.
    ///
    /// Waits up to about five seconds for KWin 6.7 and older to grant it. A
    /// screenshot Deny saved in the desktop portal keeps it off unless
    /// --override-portal-deny is given. Also loads the Cua KWin helper, when it
    /// is installed, and has KWin start it with every session.
    #[command(
        after_help = "Examples:\n  # Turn exact KWin window capture on\n  cua-driver kwin-capture on"
    )]
    On {
        /// Ignore a screenshot Deny saved in the desktop portal.
        #[arg(long)]
        override_portal_deny: bool,
    },
    /// Turn it off, remove the desktop entry and unload the Cua KWin helper.
    #[command(
        after_help = "Examples:\n  # Turn exact KWin window capture off\n  cua-driver kwin-capture off"
    )]
    Off,
}

#[derive(Debug, Subcommand)]
pub enum PerceptionCommand {
    /// Download, verify and install the worker bundle.
    ///
    /// Verifies the publisher signature over the release catalog and the
    /// archive's exact size and SHA-256 before unpacking, then swaps the bundle
    /// into place. A running Driver uses it from the next parse. The bundle
    /// includes AGPL-3.0-only model files; its licenses are in the notices
    /// directory.
    #[command(after_help = "\
Examples:
  # Install the release this Driver was built for
  cua-driver perception install
  # Install a bundle you built
  cua-driver perception install --local cua-perception.tar.gz")]
    Install {
        /// cua-perception release to install. Default: the release this Driver
        /// was built for.
        #[arg(value_name = "version", conflicts_with = "local")]
        version: Option<semver::Version>,
        /// Bundle archive or directory you built, installed without a signature
        /// check.
        #[arg(long, value_name = "PATH")]
        local: Option<PathBuf>,
    },
    /// Show the installed version, source and path.
    #[command(
        after_help = "Examples:\n  # Report the installed bundle as JSON\n  cua-driver perception status --json"
    )]
    Status {
        /// Emit machine-readable output.
        #[arg(long)]
        json: bool,
    },
    /// Delete the installed bundle.
    #[command(
        after_help = "Examples:\n  # Delete the installed bundle\n  cua-driver perception remove"
    )]
    Remove,
    /// Parse one local PNG into canonical visual regions.
    ///
    /// The capture file supplies source metadata only. The image does not
    /// become a Driver capture, and the result is marked ineligible for Driver
    /// action authority.
    #[command(
        after_help = "Examples:\n  # Parse a PNG into visual regions\n  cua-driver perception parse --image screen.png --capture capture.json --json"
    )]
    Parse {
        /// Local PNG path.
        #[arg(long, value_name = "PATH")]
        image: PathBuf,
        /// Local capture source metadata JSON path.
        #[arg(long, value_name = "PATH")]
        capture: PathBuf,
        /// Emit canonical visual-regions JSON with local-input provenance, the
        /// only output format.
        #[arg(long, required = true)]
        json: bool,
    },
}
