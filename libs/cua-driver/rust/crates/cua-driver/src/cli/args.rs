// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Every command and option. The doc comments are the `--help` text and the
//! generated reference pages (`cua-driver dump-docs`).

use crate::release_channel::ReleaseChannel;
use clap::builder::{PossibleValuesParser, TypedValueParser as _};
use clap::{value_parser, Args, Parser, Subcommand};
use cua_driver_core::image_defaults::{ImageDefaults, ImageFormat};
use cua_driver_core::ipc::lanes::LiveGrant as Grant;
use cursor_overlay::CursorConfig;
use std::path::PathBuf;

/// Cross-platform computer-use automation driver.
#[derive(Debug, Parser)]
#[command(
    name = "cua-driver",
    version,
    disable_help_subcommand = true,
    after_help = "Without a command, cua-driver runs `mcp`. The apps, computer and browser commands are the MCP tools of the same name."
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Cmd>,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List apps, windows and displays, and choose what `computer` acts on.
    ///
    /// The `apps` MCP tool. Without a subcommand it lists. Commands in one
    /// terminal share a session, so what you select stays selected for the
    /// `computer` commands after it.
    #[command(after_help = "\
Examples:
  # List apps, windows and displays
  cua-driver apps
  # Work in one app
  cua-driver apps select 844
  # Work on the whole primary display
  cua-driver apps select desktop
  # Open a page in a browser and select it
  cua-driver apps launch \"Google Chrome\" --url https://example.org")]
    Apps {
        #[command(flatten)]
        call: ToolArgs,
        #[command(subcommand)]
        command: Option<AppsCommand>,
    },

    /// See and control the selected app, or the whole display.
    ///
    /// The `computer` MCP tool. Without a subcommand it takes a screenshot and
    /// lists numbered controls. Each screenshot is good for one action, which
    /// returns the next one. Points are pixels of that screenshot.
    #[command(after_help = "\
Examples:
  # Look at the selected app, showing only matching controls
  cua-driver computer --query \"Compose|Send\"
  # Click a control by name, by row or by point
  cua-driver computer click --name Compose
  cua-driver computer click --row 4
  cua-driver computer click --point 148,218
  # Look at the whole primary display, then click on it
  cua-driver computer desktop
  cua-driver computer click --point 700,12
  # Run several actions on one view, as the MCP tool takes them
  cua-driver computer --args '{\"actions\":[{\"click\":{\"row\":0}},{\"insert\":\"Ada\"}]}'")]
    Computer {
        #[command(flatten)]
        call: ToolArgs,
        #[command(flatten)]
        picture: PictureArgs,
        #[command(flatten)]
        observe: ObserveArgs,
        #[command(subcommand)]
        command: Option<ComputerCommand>,
    },

    /// Work in a web page through the browser itself.
    ///
    /// The `browser` MCP tool. Without a subcommand it attaches and shows the
    /// tabs, controls and text of the page. --profile isolated starts a browser
    /// of its own. Attaching to your own browser takes --profile existing once.
    #[command(after_help = "\
Examples:
  # Start an isolated browser on a page
  cua-driver browser navigate https://github.com --profile isolated
  # Click and type by CSS selector
  cua-driver browser click --selector \"button[type=submit]\"
  cua-driver browser type \"Ada\" --selector \"#name\" --replace
  # Show the tabs
  cua-driver browser tabs")]
    Browser {
        #[command(flatten)]
        call: ToolArgs,
        #[command(flatten)]
        picture: PictureArgs,
        #[command(flatten)]
        page: PageArgs,
        #[command(subcommand)]
        command: Option<BrowserCommand>,
    },

    /// List, start or stop the sessions that commands share.
    ///
    /// Commands without --session use one session per terminal. A session ends
    /// when stopped, after 30 idle minutes, or with the daemon.
    #[command(after_help = "\
Examples:
  # Show open sessions
  cua-driver session
  # Keep two tasks apart in one terminal
  cua-driver session start mail
  cua-driver apps select 844 --session mail
  # End this terminal's session
  cua-driver session stop")]
    Session {
        #[command(flatten)]
        daemon: DaemonArgs,
        #[command(subcommand)]
        command: Option<SessionCommand>,
    },

    /// Run the stdio MCP server.
    ///
    /// Serves three tools. apps selects a desktop app or a whole display,
    /// computer observes it and acts on it, and browser works in web pages. On
    /// Windows and Linux, bare cua-driver mcp owns the runtime until stdin
    /// closes. On macOS it connects to CuaDriver.app to retain the app identity
    /// for desktop permissions. Pass --direct for a process-owned runtime and
    /// TCC attribution.
    #[command(after_help = "\
Examples:
  # Run the stdio MCP server (what MCP clients launch)
  cua-driver mcp
  # Allow window activation and default to JPEG screenshots
  cua-driver mcp --allow-foreground --image-format jpeg --image-quality 75
  # Connect to a daemon on an explicit socket
  cua-driver mcp --socket /tmp/cua-driver.sock")]
    Mcp(McpOptions),

    /// Run Cua Driver as a long-running daemon.
    ///
    /// The daemon owns per-process state such as accessibility snapshots,
    /// recording state, and cursor overlay state.
    #[command(after_help = "\
Examples:
  # Run the daemon in the foreground
  cua-driver serve
  # Serve on a socket of your own
  cua-driver serve --socket /tmp/cua-driver.sock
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
}

#[derive(Debug, Default, Args)]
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
}

impl CursorArgs {
    /// These options over the user's saved cursor settings.
    pub fn config(&self) -> CursorConfig {
        cursor_overlay::settings::load();
        let mut config = CursorConfig {
            enabled: !self.no_overlay,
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
    /// Never send image content to this MCP client: replace each screenshot
    /// with a text note.
    #[arg(long)]
    pub text_only: bool,
    /// Serve only the computer tool, locked to this process. Owns its runtime
    /// on every platform.
    #[arg(
        long,
        value_parser = value_parser!(u32).range(1..=i32::MAX as i64),
        conflicts_with_all = ["socket", "embedded", "allow_foreground", "allow_desktop"],
    )]
    pub pid: Option<u32>,
    /// The three-tool surface, which is the only one. Accepted for saved
    /// configurations.
    #[arg(long, hide = true)]
    pub live: bool,
    /// Allow explicit app focus, foreground input, screen crops and desktop
    /// input. Default delivery is background.
    #[arg(long)]
    pub foreground: bool,
    /// Allow apps focus, browser targeting and DevTools setup to bring windows
    /// forward. Computer input stays in the background.
    #[arg(long)]
    pub allow_foreground: bool,
    /// Allow input to a whole display, with the real pointer. Without it,
    /// computer can show the desktop and not act on it.
    #[arg(long)]
    pub allow_desktop: bool,
    /// Default screenshot format for computer and browser. Overrides
    /// image.format for this connection.
    #[arg(
        long,
        value_name = "FORMAT",
        value_parser = PossibleValuesParser::new(["png", "jpeg"]).try_map(ImageFormat::try_from),
    )]
    pub image_format: Option<ImageFormat>,
    /// Default JPEG quality (1 to 95). Overrides image.quality for this
    /// connection.
    #[arg(
        long,
        value_name = "QUALITY",
        value_parser = value_parser!(u8).range(1..=cua_driver_core::image_utils::MAX_JPEG_QUALITY as i64),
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

    /// What this connection may do, within the host's policy.
    pub fn grant(&self) -> Grant {
        Grant {
            pid: self.pid,
            foreground: self.foreground,
            allow_foreground: self.allow_foreground,
            desktop: self.allow_desktop,
            text_only: self.text_only,
            image: ImageDefaults {
                format: self.image_format,
                quality: self.image_quality,
            },
        }
    }

    /// A process-locked session never goes through a daemon.
    pub fn owns_runtime(&self) -> bool {
        self.direct || self.pid.is_some()
    }
}

/// Trusted daemon start-up inputs.
#[derive(Debug, Args)]
pub struct ServeOptions {
    /// Override the daemon socket or named-pipe path.
    #[arg(long, value_name = "PATH")]
    pub socket: Option<String>,
    /// Override the pid-file path.
    #[arg(long, value_name = "PATH")]
    pub pid_file: Option<String>,
    /// Exit when stdin closes, so the daemon never outlives its embedding host.
    #[arg(long, hide = true)]
    pub parent_liveness_stdio: bool,
    /// Refuse every action until the app that embeds this daemon has attached
    /// its policy hook. The same as require_hook in a policy file.
    #[arg(long)]
    pub require_hook: bool,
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
}

/// Options every tool command takes.
#[derive(Debug, Default, Args)]
pub struct ToolArgs {
    /// Session to use. Default: $CUA_DRIVER_SESSION, else one per terminal.
    #[arg(long, global = true, value_name = "NAME")]
    pub session: Option<String>,
    /// Print the result exactly as the MCP tool returns it.
    #[arg(long, global = true)]
    pub json: bool,
    /// The MCP tool's arguments as one JSON object, or - to read it from stdin.
    /// Takes the place of every other tool option.
    #[arg(long, value_name = "JSON")]
    pub args: Option<String>,
    #[command(flatten)]
    pub socket: SocketArg,
}

/// How to take and keep the screenshot, for `computer` and `browser`.
#[derive(Debug, Default, Args)]
pub struct PictureArgs {
    /// Save the screenshot here. Default: a private file per session, printed
    /// after each command.
    #[arg(long, global = true, value_name = "PATH")]
    pub out: Option<PathBuf>,
    /// Screenshot format.
    #[arg(long, global = true, value_name = "FORMAT", value_parser = ["png", "jpeg"])]
    pub format: Option<String>,
    /// JPEG quality (1 to 95).
    #[arg(long, global = true, value_name = "QUALITY")]
    pub quality: Option<u8>,
    /// Scale the screenshot down to at most this many pixels.
    #[arg(long, global = true, value_name = "PIXELS")]
    pub max_width: Option<u32>,
    /// Allow this command to bring windows forward. With computer it also
    /// allows foreground input and the real pointer.
    #[arg(long, global = true)]
    pub foreground: bool,
}

#[derive(Debug, Default, Args)]
pub struct ObserveArgs {
    /// Show only matching controls, a|b for either.
    #[arg(long, global = true, value_name = "TEXT")]
    pub query: Option<String>,
    /// Leave out the numbered controls.
    #[arg(long, global = true)]
    pub image_only: bool,
    /// Act only if this is still the latest view. Default: the session's
    /// latest view.
    #[arg(long, global = true, value_name = "VIEW")]
    pub view: Option<u32>,
    /// Switch to another window of the app by ID, without acting.
    #[arg(long, value_name = "ID")]
    pub window: Option<u32>,
    /// How long to wait for a change after acting, at most 3000.
    #[arg(long, global = true, value_name = "MS")]
    pub wait_ms: Option<u32>,
    /// What to wait for. Without --wait-ms, for up to 1500 ms.
    #[arg(long, global = true, value_name = "EVENT", value_parser = ["change", "window"])]
    pub wait_for: Option<String>,
}

/// Which browser and tab to work in.
#[derive(Debug, Default, Args)]
pub struct PageArgs {
    /// Browser process from `apps`.
    #[arg(long, global = true, value_name = "PID", value_parser = value_parser!(u32).range(1..))]
    pub pid: Option<u32>,
    /// Exact browser name from `apps`.
    #[arg(long, global = true, value_name = "NAME")]
    pub app: Option<String>,
    /// One window of that browser.
    #[arg(long, global = true, value_name = "ID")]
    pub window_id: Option<u32>,
    /// isolated, isolated:NAME, or existing for your own browser.
    #[arg(long, global = true, value_name = "PROFILE")]
    pub profile: Option<String>,
    /// Tab to work in, by ID.
    #[arg(long, global = true, value_name = "ID")]
    pub tab: Option<String>,
    /// Search the whole page, a|b for either.
    #[arg(long, global = true, value_name = "TEXT")]
    pub query: Option<String>,
    /// Also take a screenshot of the page.
    #[arg(long, global = true)]
    pub image: bool,
}

/// A process, or the whole display.
#[derive(Debug, Clone, PartialEq)]
pub enum Selection {
    App(u32),
    Desktop,
}

fn selection(text: &str) -> Result<Selection, &'static str> {
    match text {
        "desktop" => Ok(Selection::Desktop),
        pid => pid
            .parse()
            .map(Selection::App)
            .map_err(|_| "expected a PID from `cua-driver apps`, or desktop"),
    }
}

/// `x,y`.
fn point<T: std::str::FromStr>(text: &str) -> Result<[T; 2], &'static str> {
    text.split_once(',')
        .and_then(|(x, y)| Some([x.trim().parse().ok()?, y.trim().parse().ok()?]))
        .ok_or("expected x,y")
}

#[derive(Debug, Subcommand)]
pub enum AppsCommand {
    /// Select the app, or the whole display, that `computer` works on.
    #[command(
        after_help = "Examples:\n  # Select an app by the PID that apps lists\n  cua-driver apps select 844"
    )]
    Select {
        /// PID from `cua-driver apps`, or desktop.
        #[arg(value_name = "target", value_parser = selection)]
        target: Selection,
        /// With desktop, the display ID from `cua-driver apps`. Default: the
        /// primary one.
        #[arg(long, value_name = "ID")]
        display: Option<String>,
        /// Bring the app to the front.
        #[arg(long)]
        focus: bool,
    },
    /// Start an app and select it.
    #[command(
        after_help = "Examples:\n  # Start an app by name\n  cua-driver apps launch TextEdit"
    )]
    Launch {
        /// App name.
        #[arg(value_name = "name")]
        name: String,
        /// Open this URL or file with it. Repeat for several.
        #[arg(long = "url", value_name = "URL")]
        urls: Vec<String>,
        /// Bring the app to the front.
        #[arg(long)]
        focus: bool,
    },
    /// Open URLs in the default browser.
    #[command(
        after_help = "Examples:\n  # Open a page\n  cua-driver apps open https://example.org"
    )]
    Open {
        /// URLs to open.
        #[arg(value_name = "url", required = true)]
        urls: Vec<String>,
        /// Bring the browser to the front.
        #[arg(long)]
        focus: bool,
    },
}

/// The control an action lands on. Exactly one.
#[derive(Debug, Args)]
#[group(required = true, multiple = false)]
pub struct ControlArgs {
    /// Number of the control in the latest view.
    #[arg(long, value_name = "N")]
    pub row: Option<u32>,
    /// Exact name of the control.
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,
    /// Pixel of the screenshot, as x,y.
    #[arg(long, value_name = "X,Y", value_parser = point::<u32>)]
    pub point: Option<[u32; 2]>,
}

#[derive(Debug, Subcommand)]
pub enum ComputerCommand {
    /// Click a control.
    #[command(
        after_help = "Examples:\n  # Click a numbered control\n  cua-driver computer click --row 4"
    )]
    Click(ControlArgs),
    /// Double-click a control.
    #[command(
        after_help = "Examples:\n  # Open a file\n  cua-driver computer double-click --name report.pdf"
    )]
    DoubleClick(ControlArgs),
    /// Right-click a control.
    #[command(
        after_help = "Examples:\n  # Open a context menu\n  cua-driver computer right-click --row 7"
    )]
    RightClick(ControlArgs),
    /// Move the pointer over a point.
    #[command(
        after_help = "Examples:\n  # Reveal a tooltip\n  cua-driver computer hover 80,40 --wait-ms 2000"
    )]
    Hover {
        /// Pixel of the screenshot, as x,y.
        #[arg(value_name = "x,y", value_parser = point::<u32>)]
        to: [u32; 2],
    },
    /// Drag from one point to another.
    #[command(
        after_help = "Examples:\n  # Drag a slider\n  cua-driver computer drag 40,300 180,300"
    )]
    Drag {
        /// Where to press, as x,y.
        #[arg(value_name = "from", value_parser = point::<u32>)]
        from: [u32; 2],
        /// Where to release, as x,y.
        #[arg(value_name = "to", value_parser = point::<u32>)]
        to: [u32; 2],
    },
    /// Scroll at a point.
    #[command(
        after_help = "Examples:\n  # Scroll a list down\n  cua-driver computer scroll down 5 --at 300,400"
    )]
    Scroll {
        /// Direction.
        #[arg(value_name = "direction", value_parser = ["up", "down", "left", "right"])]
        direction: String,
        /// Notches, 1 to 50.
        #[arg(value_name = "amount", default_value_t = 5)]
        amount: u32,
        /// Pixel of the screenshot to scroll at, as x,y.
        #[arg(long, value_name = "X,Y", value_parser = point::<u32>)]
        at: [u32; 2],
    },
    /// Type text, at the caret or into a control.
    #[command(after_help = "\
Examples:
  # Type at the caret
  cua-driver computer type \"Hello\"
  # Replace what a field holds
  cua-driver computer type \"Ada\" --row 2 --replace")]
    Type {
        /// Text to type.
        #[arg(value_name = "text")]
        text: String,
        /// Number of the field in the latest view.
        #[arg(long, value_name = "N", group = "field")]
        row: Option<u32>,
        /// Exact name of the field.
        #[arg(long, value_name = "NAME", group = "field")]
        name: Option<String>,
        /// Pixel of the field in the screenshot, as x,y.
        #[arg(long, value_name = "X,Y", value_parser = point::<u32>, group = "field", conflicts_with = "replace")]
        point: Option<[u32; 2]>,
        /// Replace the value of the field instead of adding to it.
        #[arg(long, requires = "field")]
        replace: bool,
    },
    /// Press a navigation key, such as enter, tab or left.
    #[command(
        after_help = "Examples:\n  # Select to the end of the line\n  cua-driver computer key end --modifiers shift"
    )]
    Key {
        /// Key name.
        #[arg(value_name = "key")]
        key: String,
        /// Modifiers to hold: cmd, ctrl, alt, shift. Separate with commas.
        #[arg(long, value_name = "KEYS", value_delimiter = ',')]
        modifiers: Vec<String>,
    },
    /// Press a standard shortcut, such as copy, paste, save or find.
    #[command(after_help = "Examples:\n  # Save\n  cua-driver computer shortcut save")]
    Shortcut {
        /// Shortcut name.
        #[arg(value_name = "name")]
        shortcut: String,
    },
    /// Choose a menu item by its exact path.
    #[command(
        after_help = "Examples:\n  # Choose File > Save\n  cua-driver computer menu File Save"
    )]
    Menu {
        /// Menu titles, from the menu bar down.
        #[arg(value_name = "path", required = true)]
        path: Vec<String>,
    },
    /// Wait for text to appear among the controls.
    #[command(
        after_help = "Examples:\n  # Wait for a message\n  cua-driver computer expect \"Message sent\""
    )]
    Expect {
        /// Text to wait for.
        #[arg(value_name = "text")]
        text: String,
    },
    /// Select the whole display and look at it.
    ///
    /// The same as `apps select desktop` and `computer` after it. Later
    /// `computer` commands act on the display until an app is selected.
    #[command(
        after_help = "Examples:\n  # See the whole primary display\n  cua-driver computer desktop"
    )]
    Desktop {
        /// Display ID from `cua-driver apps`. Default: the primary one.
        #[arg(long, value_name = "ID")]
        display: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum BrowserCommand {
    /// Show the tabs and the current page.
    #[command(after_help = "Examples:\n  # Show the tabs\n  cua-driver browser tabs")]
    Tabs,
    /// Go to a URL.
    #[command(
        after_help = "Examples:\n  # Open a page\n  cua-driver browser navigate https://github.com"
    )]
    Navigate {
        /// An http or https URL, or about:blank.
        #[arg(value_name = "url")]
        url: String,
    },
    /// Click an element.
    #[command(
        after_help = "Examples:\n  # Click by CSS selector\n  cua-driver browser click --selector \"button[aria-label='Compose']\""
    )]
    Click(PageTarget),
    /// Type text into the focused element or a selector.
    #[command(
        after_help = "Examples:\n  # Fill in a field\n  cua-driver browser type \"Ada\" --selector \"#name\" --replace"
    )]
    Type {
        /// Text to type.
        #[arg(value_name = "text")]
        text: String,
        /// CSS selector of the field.
        #[arg(long, value_name = "CSS")]
        selector: Option<String>,
        /// Replace what the field holds.
        #[arg(long)]
        replace: bool,
    },
    /// Scroll the page, or what is at a point.
    #[command(after_help = "Examples:\n  # Scroll down\n  cua-driver browser scroll down")]
    Scroll {
        /// Direction.
        #[arg(value_name = "direction", value_parser = ["up", "down", "left", "right"])]
        direction: String,
        /// CSS pixels.
        #[arg(value_name = "pixels")]
        amount: Option<f64>,
        /// Page point to scroll at, as x,y.
        #[arg(long, value_name = "X,Y", value_parser = point::<f64>)]
        at: Option<[f64; 2]>,
    },
    /// Run JavaScript in the page and print its result.
    #[command(
        after_help = "Examples:\n  # Read the title\n  cua-driver browser eval document.title"
    )]
    Eval {
        /// JavaScript, awaited.
        #[arg(value_name = "code")]
        code: String,
    },
    /// Send one Chrome DevTools Protocol command.
    #[command(
        after_help = "Examples:\n  # Reload the page\n  cua-driver browser cdp Page.reload '{\"ignoreCache\":true}'"
    )]
    Cdp {
        /// Method, such as Page.reload.
        #[arg(value_name = "method")]
        method: String,
        /// Parameters as a JSON object.
        #[arg(value_name = "params", value_parser = json_object)]
        params: Option<serde_json::Value>,
    },
    /// Switch to a tab.
    #[command(after_help = "Examples:\n  # Switch by tab ID\n  cua-driver browser tab t2")]
    Tab {
        /// Tab ID from `cua-driver browser tabs`.
        #[arg(value_name = "id")]
        id: String,
    },
}

/// Exactly one way to name an element of the page.
#[derive(Debug, Args)]
#[group(required = true, multiple = false)]
pub struct PageTarget {
    /// CSS selector.
    #[arg(long, value_name = "CSS")]
    pub selector: Option<String>,
    /// Page point, as x,y in CSS pixels.
    #[arg(long, value_name = "X,Y", value_parser = point::<f64>)]
    pub point: Option<[f64; 2]>,
}

fn json_object(text: &str) -> Result<serde_json::Value, String> {
    let value: serde_json::Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    value
        .is_object()
        .then_some(value)
        .ok_or_else(|| "expected a JSON object".into())
}

#[derive(Debug, Default, Subcommand)]
pub enum SessionCommand {
    /// Show open sessions. The default subcommand.
    #[default]
    #[command(
        after_help = "Examples:\n  # Show open sessions as JSON\n  cua-driver session list --json"
    )]
    List,
    /// Open a session.
    ///
    /// Opening one is optional: the first command that names a session opens it.
    #[command(after_help = "Examples:\n  # Open a named session\n  cua-driver session start mail")]
    Start {
        /// Session name. Default: this terminal's session.
        #[arg(value_name = "name")]
        name: Option<String>,
    },
    /// End a session and forget its selection, views and isolated browser.
    #[command(after_help = "Examples:\n  # End a named session\n  cua-driver session stop mail")]
    Stop {
        /// Session name. Default: this terminal's session.
        #[arg(value_name = "name")]
        name: Option<String>,
    },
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
    /// New MCP sessions use image.format (png or jpeg) and image.quality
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
  # Default to JPEG screenshots in new MCP sessions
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
