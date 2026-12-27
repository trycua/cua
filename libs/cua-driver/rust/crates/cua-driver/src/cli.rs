// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! CLI subcommand parsing and execution.
//!
//! Subcommand dispatch (mirrors the Swift cua-driver CLI):
//!
//!   cua-driver                              → mcp server (default)
//!   cua-driver mcp                          → mcp server (explicit)
//!   cua-driver list-tools                   → print all tool names + descriptions
//!   cua-driver describe <tool>              → print tool schema
//!   cua-driver call <tool> [json-args]      → invoke tool, print result
//!   cua-driver <tool> [json-args]           → shorthand for call (snake_case names)
//!   cua-driver perception parse ...         → parse a local PNG without action authority
//!
//! Cursor-overlay flags (--cursor-theme, --no-overlay, etc.) are consumed by
//! `CursorConfig::from_args()` and are ignored here.

use cua_driver_core::image_defaults::{ImageDefaults, ImageFormat};
use std::sync::Mutex;

/// Which CLI command was requested.
pub enum Command {
    Mcp {
        /// Select an explicit daemon socket/pipe path. Without one, Windows
        /// and Linux own a direct runtime while macOS uses the default app
        /// daemon to preserve TCC attribution.
        socket: Option<String>,
        /// Own the runtime in this MCP process. On macOS this is an explicit
        /// TCC-attribution choice; it is mutually exclusive with `--socket`.
        direct: bool,
        /// Repeatable trusted launch grants for residual standard-mode
        /// boundaries, for example `--grant existing-profile`.
        grants: Vec<String>,
        /// Never return image content to this MCP client (`--text-only`).
        text_only: bool,
        /// `--pid PID [--foreground]` locks the live `computer` tool to one
        /// process. `--live` or `--foreground` without `--pid` asks for the
        /// packed desktop surface explicitly.
        live: Option<crate::live::Grant>,
        /// `--legacy-mcp`: always serve the full legacy tool surface.
        legacy: bool,
    },
    ListTools,
    Describe(String),
    Call {
        tool: String,
        json_args: Option<serde_json::Value>,
        screenshot_out_file: Option<String>,
        /// Print the result's text content blocks (`--text`) instead of its
        /// structured JSON.
        text: bool,
        /// Override the required daemon socket/pipe path (matches `--socket`
        /// semantics for `serve` / `status` / `stop`). Defaults to
        /// `serve::default_socket_path()` when None.
        socket: Option<String>,
    },
    /// `cua-driver connect`: connect Claude Code, Codex, Cursor and Factory Droid.
    Connect {
        clients: Vec<String>,
        dry_run: bool,
        /// Switch an agent that uses another Cua Driver to this one.
        replace: bool,
        json: bool,
    },
    McpConfig {
        client: Option<String>,
        /// Skip installing the skill pack for `client` (`--no-skills`).
        no_skills: bool,
    },
    Serve {
        socket: Option<String>,
        pid_file: Option<String>,
        /// Immutable agent-authorization mode selected at trusted daemon
        /// startup. This is distinct from the macOS OS-permissions gate.
        permission_mode: Option<String>,
        /// Deliberate unrestricted-mode selector and risk acknowledgement.
        dangerously_bypass_approvals: bool,
        /// Immutable narrow-only capability manifest selected by the trusted
        /// launcher. Required in bounded mode and optional in other profiles.
        capability_manifest: Option<String>,
        /// Deliberate launch-time confirmation that the manifest was reviewed.
        approve_capability_manifest: bool,
        /// True when `--no-permissions-gate` is on argv.  The env-var
        /// `CUA_DRIVER_RS_PERMISSIONS_GATE=0` short-circuits the gate too
        /// (checked inside the gate itself), so the flag is only one of
        /// two opt-out signals.
        no_permissions_gate: bool,
        no_automation_prompts: bool,
        /// Repeatable trusted launch grants.
        grants: Vec<String>,
    },
    Stop {
        socket: Option<String>,
        expected_pid: Option<u32>,
    },
    Grant {
        subcommand: GrantSubcommand,
        socket: Option<String>,
        json: bool,
    },
    Revoke {
        socket: Option<String>,
        session: Option<String>,
        all: bool,
        grant: Option<String>,
        browsers: Vec<String>,
        json: bool,
    },
    Status {
        socket: Option<String>,
        pid_file: Option<String>,
    },
    /// `cua-driver sessions list [--json]` — content-free operator view of
    /// the live sessions owned by the selected daemon runtime.
    Sessions {
        json: bool,
        socket: Option<String>,
    },
    Recording {
        subcommand: String,
        args: Vec<String>,
        socket: Option<String>,
    },
    DumpDocs {
        pretty: bool,
        doc_type: String,
    },
    Update {
        apply: bool,
        json: bool,
    },
    /// `cua-driver check-update [--json] [--no-cache]` — pure check verb.
    /// Never installs; the apply path stays on `update --apply` so the
    /// "did anything change on disk?" question is unambiguous from argv.
    /// Mirror of the `check_for_update` MCP tool — both routes share
    /// `crate::version_check::check_update_state`.
    CheckUpdate {
        json: bool,
        no_cache: bool,
    },
    /// Persist or inspect the stable/nightly release preference.
    Channel {
        subcommand: String,
        value: Option<String>,
        json: bool,
    },
    Doctor {
        json: bool,
        /// macOS: make LaunchServices forget every other copy of the app.
        fix: bool,
    },
    /// `cua-driver permissions status|grant [--json]` — report TCC status
    /// (with source attribution + a live capture probe) or raise the
    /// correctly-attributed grant by launching CuaDriver via LaunchServices.
    Permissions {
        subcommand: String,
        json: bool,
    },
    /// `cua-driver permissions vnc shot|click|type-env`: approve the
    /// permission prompts through the Mac's Screen Sharing (VNC) server.
    PermissionsVnc {
        args: Vec<String>,
    },
    Config {
        /// `show` | `get` | `set` | `reset` (None → show)
        subcommand: Option<String>,
        /// key arg for `get`/`set`
        key: Option<String>,
        /// value arg for `set`
        value: Option<String>,
        socket: Option<String>,
    },
    /// Content-free telemetry preference, inspection, and installer hooks.
    Telemetry(TelemetryCommand),
    /// `cua-driver autostart {enable|disable|status|kick}` —
    /// platform-native auto-start so `cua-driver serve` comes up on
    /// every logon. Windows: Scheduled Task with LogonType=Interactive
    /// (lands in Session 1+). macOS / Linux: not yet implemented; the
    /// stub returns a helpful "use install-local.sh --autostart"
    /// message. See `crates/cua-driver/src/autostart.rs`.
    Autostart {
        subcommand: String,
    },
    /// `cua-driver kwin-capture {status|on|off}`: the operator's switch for
    /// exact KWin window capture and activation (Linux).
    KwinCapture {
        subcommand: String,
        override_portal_deny: bool,
    },
    /// `cua-driver manifest` — emit a stable JSON description of the CLI
    /// surface (subcommands, args, MCP invocation, version).
    ///
    /// Designed for downstream consumers (Hermes, Claude Code, future
    /// SDKs) so they can drop hardcoded launch argv such as
    /// `_CUA_DRIVER_ARGS = ["mcp"]` and read the canonical invocation
    /// from the binary itself. `schema_version` keys the manifest shape
    /// so consumers can branch on additive changes.
    ///
    /// Mirrors the existing `dump-docs` shape (read-only inspection
    /// subcommand) and is purely additive: never removes a field,
    /// never renames an existing one.
    Manifest {
        pretty: bool,
    },
    /// `cua-driver skills {install|update|uninstall|status|path}` —
    /// agent skill-pack management. The verb is the ONLY way a user
    /// installs or updates the cua-driver skill pack into their agent
    /// dirs (Claude Code / Codex / Prime Agent / OpenClaw / OpenCode); the install
    /// scripts never touch ~/.claude/skills/ etc. directly. `install`
    /// fetches the matching versioned release asset
    /// (`cua-driver-rs-v<v>-skills.tar.gz` — the asset filename keeps
    /// the legacy `-rs` for backward-compat with pinned URLs) from
    /// GitHub, places it under `<HomeDir>/skills/cua-driver/`, and
    /// symlinks into each detected agent's `skills/` dir. See
    /// `crates/cua-driver/src/skills.rs`.
    Skills {
        subcommand: String,
        flags: Vec<String>,
    },
    /// Local-file-only visual parsing and the lifecycle of its optional
    /// worker bundle.
    Perception {
        args: Vec<String>,
    },
    /// Trusted local cursor-theme authoring and installation workflow. The
    /// actual parser/compiler is a separate short-lived executable so Lottie,
    /// ZIP, and JSON are not linked into the privileged daemon.
    CursorTheme {
        args: Vec<String>,
    },
}

pub enum GrantSubcommand {
    Status,
    ExistingProfile {
        browsers: Vec<String>,
        ttl: Option<String>,
    },
    Revoke {
        grant: String,
        browsers: Vec<String>,
    },
}

pub enum TelemetryCommand {
    InstallEvent,
    Enable,
    Disable,
    Status { json: bool },
    ResetId,
    Inspect { event: String },
}

/// Flags whose next token is a value (not a subcommand).
/// We skip both the flag and its value when scanning for the subcommand.
const VALUE_FLAGS: &[&str] = &[
    "--cursor-theme",
    "--cursor-reduced-motion",
    "--glide-ms",
    "--dwell-ms",
    "--idle-hide-ms",
    "--screenshot-out-file",
    "--client",
    "--socket",
    "--permission-mode",
    "--grant",
    "--browser",
    "--ttl",
    "--capability-manifest",
    "--pid-file",
    "--expected-pid",
    "--type",
    "--host-bundle-id",
    "--pid",
    "--strategy",
    "--window-id",
    "--session",
    "--profile-mode",
    "--profile-name",
    "--archive",
    "--image",
    "--image-format",
    "--image-quality",
    "--capture",
    // `cursor motion` options.
    "--style",
    "--timing",
    "--effects",
    // `permissions vnc` options.
    "--server",
    "--label",
];

/// Authorization selectors are trusted-daemon startup inputs. Direct MCP
/// accepts their environment-variable equivalents, while a daemon-backed MCP
/// client inherits the already-fixed profile through `--socket`. Silently
/// consuming these flags on `mcp` would leave the default profile active while
/// telling the operator nothing.
const SERVE_ONLY_AUTHORIZATION_FLAGS: &[&str] = &[
    "--permission-mode",
    "--capability-manifest",
    "--approve-capability-manifest",
    "--dangerously-bypass-approvals",
    "--no-permissions-gate",
    "--no-automation-prompts",
];

fn serve_only_authorization_flag(args: &[String]) -> Option<&'static str> {
    SERVE_ONLY_AUTHORIZATION_FLAGS.iter().copied().find(|flag| {
        args.iter().any(|arg| {
            arg == flag
                || arg
                    .strip_prefix(flag)
                    .is_some_and(|remainder| remainder.starts_with('='))
        })
    })
}

/// The finite command in argv, as the closed name telemetry counts. Neither
/// the tool of a `call` nor any argument is looked at.
fn finite_command(args: &[String]) -> Option<&'static str> {
    if prints_help_or_version(args) {
        return None;
    }
    finite_command_name(positional_args(args).first().copied()?)
}

// Armed before parsing so validation failures and early exits have the same
// completion path as a normal return.
static FINITE: Mutex<Option<&'static str>> = Mutex::new(None);

/// Consume the observation once, including when a closed pipe ends a command.
pub fn complete(code: i32) -> bool {
    let command = FINITE.lock().unwrap_or_else(|p| p.into_inner()).take();
    let Some(command) = command else { return false };
    crate::telemetry::record_cli_completed(command, code);
    true
}

/// Early exits do not unwind the stack or return to main.
pub fn exit(code: i32) -> ! {
    complete(code);
    std::process::exit(code)
}

fn positional_args(args: &[String]) -> Vec<&str> {
    let mut positionals = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if VALUE_FLAGS.contains(&arg) {
            index += 2;
        } else if arg.starts_with('-') {
            index += 1;
        } else {
            positionals.push(arg);
            index += 1;
        }
    }
    positionals
}

fn prints_help_or_version(args: &[String]) -> bool {
    args.iter()
        .any(|arg| matches!(arg.as_str(), "--help" | "-h" | "--version" | "-V"))
}

/// True when argv runs a long-lived transport rather than a finite command:
/// `mcp`, `serve`, or a bare invocation (which runs MCP). `--help` and
/// `--version` always print and exit, so they are finite.
pub fn is_long_lived_transport_command(args: &[String]) -> bool {
    if prints_help_or_version(args) {
        return false;
    }
    if args.first().is_some_and(|arg| arg == "live") {
        return true;
    }
    matches!(
        positional_args(args).first().copied(),
        None | Some("mcp" | "serve")
    )
}

fn finite_command_name(verb: &str) -> Option<&'static str> {
    Some(match verb {
        "mcp" | "serve" | "telemetry" | "live" => return None,
        "list-tools" => "list_tools",
        "describe" => "describe",
        "mcp-config" => "mcp_config",
        "connect" => "connect",
        "manifest" => "manifest",
        "stop" => "stop",
        "grant" => "grant",
        "revoke" => "revoke",
        "status" => "status",
        "sessions" => "sessions",
        "recording" => "recording",
        "dump-docs" => "dump_docs",
        "update" => "update",
        "check-update" => "check_update",
        "channel" => "channel",
        "doctor" => "doctor",
        "diagnose" => "diagnose",
        "test" => "test",
        "permissions" => "permissions",
        "autostart" => "autostart",
        "kwin-capture" => "kwin_capture",
        "skills" => "skills",
        "perception" => "perception",
        "cursor-theme" => "cursor_theme",
        "config" => "config",
        _ => "call",
    })
}

const LIVE_USAGE: &str = "Usage: cua-driver mcp --pid PID [--foreground] [--image-format png|jpeg] [--image-quality 1..95]\n       cua-driver live --pid PID [--foreground] [--image-format png|jpeg] [--image-quality 1..95]\nLive MCP for one authorized process: a single computer tool. Authorizes observation of all visible windows of this process and allows window actions subject to Driver policy. Default delivery is background. --foreground permits focus changes, real pointer movement and screen crops that can include content over the window.";

// Each of these would silently change what the live engine authorizes or
// returns, so it is refused rather than ignored.
fn live_refusal(flag: &str) -> String {
    match flag {
        "--socket" => "--socket is unavailable: live mode owns its runtime".into(),
        "--text-only" => "--text-only is unavailable: live mode returns window images".into(),
        other => format!("{other} is not a live option"),
    }
}

fn image_options(args: &[String]) -> Result<ImageDefaults, String> {
    let option = |name: &str| {
        let mut values = flag_values(args, name);
        if values.len() > 1 {
            return Err(format!("{name} given twice"));
        }
        Ok(values.pop())
    };
    let format = option("--image-format")?
        .map(|value| ImageFormat::try_from(value).map_err(|_| "--image-format must be png or jpeg"))
        .transpose()?;
    let quality = option("--image-quality")?
        .map(|value| {
            value
                .parse::<u8>()
                .ok()
                .filter(|v| (1..=cua_driver_core::image_utils::MAX_JPEG_QUALITY).contains(v))
                .ok_or("--image-quality must be an integer from 1 to 95")
        })
        .transpose()?;
    Ok(ImageDefaults { format, quality })
}

/// `cua-driver mcp --pid PID [--foreground] [--direct]`, or the earlier
/// spellings `mcp --live --pid PID` and `live --pid PID`. None for every
/// command line without `--pid`, so `mcp` parses as before. `Err(None)`
/// asks for help.
fn parse_live(args: &[String]) -> Option<Result<crate::live::Grant, Option<String>>> {
    let (mcp, rest): (bool, Vec<&str>) = match args.split_first() {
        Some((first, rest)) if first == "live" => {
            (false, rest.iter().map(String::as_str).collect())
        }
        _ if args.iter().any(|a| a == "--pid") => {
            let at = args.iter().position(|a| a == "mcp")?;
            let rest = args.iter().enumerate().filter(|(i, _)| *i != at);
            (true, rest.map(|(_, a)| a.as_str()).collect())
        }
        _ => return None,
    };
    let fail = |message: String| Some(Err(Some(message)));
    let (mut pid, mut foreground, mut seen) = (None, false, Vec::new());
    let mut words = rest.into_iter();
    while let Some(word) = words.next() {
        if seen.contains(&word) {
            return fail(format!("{word} given twice"));
        }
        seen.push(word);
        match word {
            "-h" | "--help" => return Some(Err(None)),
            "--live" | "--direct" if mcp => {}
            "--foreground" => foreground = true,
            "--image-format" | "--image-quality" => {
                if words.next().is_none() {
                    return fail(format!("{word} needs a value"));
                }
            }
            _ if word.starts_with("--image-format=") || word.starts_with("--image-quality=") => {}
            "--pid" => match words.next().map(str::parse::<i32>) {
                Some(Ok(value @ 1..)) => pid = Some(value as u32),
                _ => return fail("--pid needs a process id from 1 to 2147483647".into()),
            },
            other => return fail(live_refusal(other)),
        }
    }
    match pid {
        Some(pid) => Some(
            image_options(args)
                .map(|image| crate::live::Grant {
                    pid: Some(pid),
                    foreground,
                    image,
                    ..Default::default()
                })
                .map_err(Some),
        ),
        None => fail("--pid PID is required".into()),
    }
}

/// `cua-driver mcp` without `--pid`. Serves the packed desktop surface unless
/// `--embedded`, `--legacy-mcp`, `--text-only`, or MCP envelopes ask for the
/// legacy one. Explicit live permissions and image preferences require the
/// packed surface.
fn mcp_command(
    args: &[String],
    socket: Option<String>,
    grants: Vec<String>,
) -> Result<Command, String> {
    let has = |flag: &str| args.iter().any(|a| a == flag);
    // `mcp --pid` always parses as a live grant. Never drop it silently.
    if has("--pid") {
        return Err("--pid belongs after the mcp subcommand: cua-driver mcp --pid PID".into());
    }
    let foreground = has("--foreground");
    // Keep the historical direct runtime for --foreground and --live.
    // Session preferences alone retain the normal daemon path on macOS.
    let direct = has("--live") || foreground || has("--direct");
    let allow_foreground = has("--allow-foreground");
    let image = image_options(args)?;
    let explicit = has("--live") || foreground || allow_foreground || !image.is_empty();
    if explicit {
        if socket.is_some() && direct {
            return Err(live_refusal("--socket"));
        }
        if let Some(flag) = ["--legacy-mcp", "--text-only", "--embedded"]
            .into_iter()
            .find(|flag| has(flag))
        {
            return Err(live_refusal(flag));
        }
    }
    Ok(Command::Mcp {
        socket,
        direct,
        grants,
        text_only: has("--text-only"),
        live: explicit.then_some(crate::live::Grant {
            pid: None,
            foreground,
            allow_foreground,
            image,
        }),
        legacy: has("--legacy-mcp"),
    })
}

/// Warning emitted when `--foreground` alone forces `direct = true` on macOS.
fn foreground_direct_warning(
    macos: bool,
    foreground: bool,
    explicit_direct: bool,
    explicit_live: bool,
) -> Option<&'static str> {
    (macos && foreground && !explicit_direct && !explicit_live).then_some(
        "cua-driver mcp: --foreground forces a direct runtime on macOS (TCC permissions attach to \
         this host process instead of CuaDriver.app). Use --allow-foreground instead for \
         daemon-backed prompt focus with CuaDriver.app TCC attribution, or pass --direct \
         explicitly to silence this warning.",
    )
}

fn parse_mcp_command(args: &[String], socket: Option<String>, grants: Vec<String>) -> Command {
    let command = mcp_command(args, socket, grants).unwrap_or_else(|error| {
        eprintln!("cua-driver mcp: {error}");
        exit(64);
    });
    if let Some(warning) = foreground_direct_warning(
        cfg!(target_os = "macos"),
        args.iter().any(|a| a == "--foreground"),
        args.iter().any(|a| a == "--direct"),
        args.iter().any(|a| a == "--live"),
    ) {
        eprintln!("{warning}");
    }
    command
}

/// Parse the first non-flag positional argument from argv to determine which
/// subcommand to run.  Cursor-overlay flags are consumed by `CursorConfig`
/// independently; we only care about the first non-`--` arg here.
pub fn parse_command() -> Command {
    let args: Vec<String> = std::env::args().skip(1).collect();

    crate::broken_pipe::install_for_finite_command(&args);
    if !crate::telemetry::is_wrapped_cli_child() {
        if let Some(command) = finite_command(&args) {
            *FINITE.lock().unwrap_or_else(|p| p.into_inner()) = Some(command);
        }
    }
    if let Some(live) = parse_live(&args) {
        match live {
            Ok(grant) => {
                return Command::Mcp {
                    socket: None,
                    direct: true,
                    grants: Vec::new(),
                    text_only: false,
                    live: Some(grant),
                    legacy: false,
                }
            }
            Err(None) => {
                println!("{LIVE_USAGE}");
                exit(0);
            }
            Err(Some(error)) => {
                eprintln!("cua-driver mcp --pid: {error}\n{LIVE_USAGE}");
                exit(64);
            }
        }
    }
    // Handle --version / -V before any other parsing so they are never
    // silently stripped as "bare flags" and swallowed by MCP mode.
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("cua-driver {}", env!("CARGO_PKG_VERSION"));
        exit(0);
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        if let Some(help) = command_help(&args) {
            print!("{help}");
            exit(0);
        }
        println!(
            "cua-driver {} — cross-platform computer-use automation driver",
            env!("CARGO_PKG_VERSION")
        );
        println!("Usage: cua-driver [SUBCOMMAND] [OPTIONS]");
        println!("Subcommands: {}", HELP_SUBCOMMANDS.join(", "));
        println!();
        println!("permissions options (macOS):");
        println!("  cua-driver permissions status   Show whether Cua Driver can use your mouse and keyboard (Accessibility)");
        println!("                                  and see your screen (Screen Recording). Never asks for anything. If Cua");
        println!("                                  Driver isn't running, it starts briefly in the background to check, so");
        println!("                                  the answer is Cua Driver's own, not your terminal's. Add --json for data.");
        println!("  cua-driver permissions grant    Open a short guide that walks you through both switches in System");
        println!("                                  Settings, one at a time, then takes a test screenshot to confirm.");
        println!("  cua-driver permissions vnc      For a Mac nobody is sitting at: screenshot, click and type through its");
        println!("                                  Screen Sharing (VNC) server, so the owner (or an agent they authorize)");
        println!("                                  can approve the prompts that `permissions grant` raises. Runs on any OS:");
        println!("    shot <out.png>                Save the screen. Coordinates below are pixels in this image.");
        println!("    click <x> <y> --label <text>  Click, and log what the click approves.");
        println!("    type-env <NAME>               Type the value of environment variable NAME, then Return.");
        println!("    --server <host[:port]>        Default $CUA_VNC_SERVER, port 5900. Credentials come only from");
        println!("                                  CUA_VNC_USER and CUA_VNC_PASSWORD, never from the command line.");
        println!();
        println!("Updating cua-driver:");
        println!("  cua-driver check-update         Ask GitHub whether a newer release is available. Read-only.");
        println!("                                  Default output is human-friendly text.");
        println!("    --json                        Emit a machine-readable JSON payload (same shape as the");
        println!("                                  check_for_update MCP tool). Hermes branches on update_available.");
        println!("    --no-cache                    Skip the 1-hour on-disk cache and force a fresh GitHub round-trip.");
        println!("  cua-driver update               Same check as above, then suggest --apply if outdated.");
        println!("    --apply                       Download + install the latest release via the canonical installer.");
        println!("    --json                        Emit the structured check payload (does not change --apply behaviour).");
        println!("  cua-driver channel status      Show the saved stable/nightly update channel.");
        println!("  cua-driver channel set <name>  Save stable or nightly; run update --apply to switch binaries.");
        println!("    --json                        Emit machine-readable channel state.");
        println!();
        println!("autostart options (Windows-only today):");
        println!("  cua-driver autostart enable     Register a logon Scheduled Task so serve starts at every interactive logon.");
        println!("  cua-driver autostart disable    Remove the autostart entry. No-op if not registered.");
        println!("  cua-driver autostart status     Print whether the entry is registered + whether the daemon is running.");
        println!("  cua-driver autostart kick       Start the entry now without re-logging.");
        println!();
        println!("kwin-capture options (Linux, KDE Plasma Wayland):");
        println!("  cua-driver kwin-capture status  Show whether exact KWin window capture and activation is on.");
        println!("  cua-driver kwin-capture on      Turn it on; no restart. On KWin 6.7 and older this also writes");
        println!("                                  the desktop entry KWin checks. A screenshot Deny saved in the desktop");
        println!("                                  portal keeps it off; add --override-portal-deny to ignore that.");
        println!("                                  It also loads the Cua KWin helper, when that is installed, and");
        println!("                                  has KWin start it with every session.");
        println!("  cua-driver kwin-capture off     Turn it off from the next call, remove the desktop entry, and");
        println!("                                  unload the helper.");
        println!();
        println!("skills options (agent skill-pack management, opt-in):");
        println!("  cua-driver skills install       Fetch the versioned skill pack from GitHub Releases and symlink it");
        println!("                                  into each detected agent's skills/ dir (Claude Code, Codex, Prime Agent,");
        println!("                                  OpenClaw, OpenCode, DeepSeek Harness). Idempotent. Never overwrites existing user links.");
        println!("  cua-driver skills update        Re-fetch the skill pack from GitHub, refreshing the local copy + links.");
        println!("  cua-driver skills uninstall     Remove the agent symlinks. Add --all to also delete the local copy.");
        println!("  cua-driver skills status        Report local install state + per-agent link state. Read-only.");
        println!("  cua-driver skills path          Print where the local skill pack lives.");
        println!("  --from main                     (install only) Fetch latest from main branch instead of the tagged release.");
        println!();
        println!("local perception (optional cua-perception worker for parse_visual_regions):");
        println!("  cua-driver perception install [<version>]");
        println!("                                  Download, verify and install the worker and its models (about 425 MB).");
        println!("    --local <archive-or-dir>      Install a bundle you built, without a signature check.");
        println!("  cua-driver perception status    Show the installed version, source and path. Add --json for data.");
        println!("  cua-driver perception remove    Delete the installed bundle.");
        println!("  cua-driver perception parse --image <png> --capture <capture.json> --json");
        println!("  The capture file supplies source metadata only; the image is never registered as a reusable capture.");
        println!();
        println!("agent authorization (serve only):");
        println!("  --no-automation-prompts        Refuse scripting actions without granted macOS Automation consent.");
        println!("  --permission-mode <mode>        standard (default), bounded, or unrestricted.");
        println!(
            "  --grant existing-profile       Pre-authorize existing logged-in Chromium attachment"
        );
        println!("                                  for this runtime. Repeatable for future grant types.");
        println!(
            "  --dangerously-bypass-approvals  Select unrestricted mode and acknowledge its risk."
        );
        println!("                                  The mode is fixed for the daemon lifetime and cannot");
        println!("                                  be changed by a tool call.");
        println!("                                  This is separate from --no-permissions-gate, which only");
        println!(
            "                                  controls the macOS OS-permission onboarding UI."
        );
        println!(
            "  --capability-manifest <path>    Narrow-only tool/resource manifest; required in bounded mode."
        );
        println!("  --approve-capability-manifest   Required with --capability-manifest; the trusted launcher asserts");
        println!("                                  that the human reviewed this exact manifest at startup.");
        println!();
        println!("authorization grants & revocation (live, no restart required):");
        println!("  cua-driver grant existing-profile [--browser <product|all>]... [--ttl <dur>]");
        println!("                                      Interactively grant existing-profile attachment in");
        println!("                                      standard mode (requires human confirmation on a TTY).");
        println!("  cua-driver grant status [--json]    Show active startup and live grants.");
        println!("  cua-driver grant revoke existing-profile [--browser <product>]...");
        println!("                                      Revoke an active existing-profile grant immediately.");
        println!("  cua-driver revoke --session <id>    Stop and revoke one session's grants.");
        println!("  cua-driver revoke --grant <name>    Revoke one active grant (optionally --browser <name>).");
        println!("  cua-driver revoke --all             Stop and revoke every live session and active grant.");
        println!("                                      Revocation is deny-only and never needs confirmation.");
        println!();
        println!("mcp options:");
        println!("  Use apps and computer for desktop apps. When allowed, browser attaches");
        println!("  to the selected or front browser and returns page changes after each batch.");
        println!("  Use recording to record the session when available.");
        println!("  --pid <pid>             Serve only computer, locked to this process.");
        println!("  --allow-foreground      Allow app focus and browser activation, keeping background input.");
        println!("  --foreground            Use the real pointer and leave focus with the target.");
        println!("  --image-format <fmt>    Default screenshot format for computer and browser (png or jpeg).");
        println!("  --image-quality <n>     Default JPEG quality (1 to 95).");
        println!("  --legacy-mcp            Serve the full legacy tool surface.");
        println!("  --direct                Own the runtime in this MCP process. On macOS this");
        println!("                          deliberately attributes TCC to the invoking host.");
        println!("                          Mutually exclusive with --socket.");
        println!("  --embedded              Declare embedding-host mode (also:");
        println!("                          CUA_DRIVER_EMBEDDED=1). Without --direct, the host");
        println!("                          must start `cua-driver serve --embedded` and pass");
        println!("                          its private endpoint with --socket.");
        println!("                          See Skills/cua-driver/EMBEDDING.md.");
        println!(
            "  --host-bundle-id <id>   Advisory host bundle id label for check_permissions output."
        );
        println!("  --socket <path>         Select an explicit daemon socket/pipe endpoint.");
        println!("  --text-only             Never send image content to this MCP client: request");
        println!("                          tools without screenshots and replace any remaining");
        println!("                          image block with a text note. For text-only models.");
        println!();
        println!("agent cursor overlay (serve only — needs the daemon UI runloop):");
        println!("  The overlay is ON by default: every MCP session automatically gets its own");
        println!(
            "  cursor (keyed by session id) that shows where the agent acts without moving the"
        );
        println!("  real pointer. It is removed when the session ends. A pure accessibility (AX)");
        println!(
            "  action snaps the cursor with a brief pulse on its first action instead of a long"
        );
        println!("  glide, so it can be easy to miss — do a pixel click or hover first");
        println!("  for a visibly gliding demo. These flags tune the overlay on `serve`/`mcp`:");
        println!("  --no-overlay            Disable the cursor overlay entirely for this daemon.");
        println!("  --cursor-theme <id>     Select an installed theme (default: cua.default).");
        println!("  --cursor-reduced-motion <auto|on|off>");
        println!("                          Follow the OS setting, force stills, or allow motion.");
        println!("  Set these on `cua-driver serve`; MCP and one-shot CLI processes are clients");
        println!("  and do not own the daemon's overlay configuration or UI runloop.");
        println!();
        println!("cursor-theme options (trusted local workflow):");
        println!("  cua-driver cursor-theme validate <source.lottie>");
        println!("  cua-driver cursor-theme build <source.lottie> --output <theme.cua-theme>");
        println!("  cua-driver cursor-theme inspect <theme.cua-theme> [--json]");
        println!("  cua-driver cursor-theme preview <theme.cua-theme> --output <directory>");
        println!("  cua-driver cursor-theme install <theme.cua-theme>");
        println!("  cua-driver cursor-theme list [--json]");
        println!("  cua-driver cursor-theme uninstall <theme-id>");
        println!("                                  Theme installation is local-only and is never an agent tool.");
        println!();
        println!("cursor options (forwards to set_agent_cursor on the daemon):");
        println!(
            "  cua-driver cursor motion --session <label> [--style <name>] [--timing <timing>]"
        );
        println!("                           [--effects trail=on,glow=off,...] [--glide-ms <ms>]");
        println!("    --style     signature_arc (default), spring_settle, magnetic, comet_swoop,");
        println!("                adaptive, or classic (the previous Dubins glide).");
        println!("    --timing    native (the style's own), fitts (distance and target size), or");
        println!("                fixed (--glide-ms, 1430 ms when 0).");
        println!("    --effects   trail, glow, magnet, ripple, squish set to on, off, or default.");
        println!();
        println!("manifest options:");
        println!("  cua-driver manifest             Emit a stable JSON description of this CLI's surface");
        println!("                                  (subcommands, args, MCP invocation, version). Read-only.");
        println!(
            "                                  Consumers (Hermes, Claude Code, …) read it to drop"
        );
        println!("                                  hardcoded launch argv like _CUA_DRIVER_ARGS = [\"mcp\"].");
        println!("    --pretty / -p                 Pretty-print the JSON.");
        println!();
        println!("doctor options (`test` and `diagnose` are aliases):");
        println!("  --json                  Emit the probe report as JSON for scripting.");
        exit(0);
    }

    // Collect named flag values we care about.
    let screenshot_out_file = flag_value(&args, "--screenshot-out-file");
    let text_output = args.iter().any(|a| a == "--text");
    let mcp_client = flag_value(&args, "--client");
    let socket = flag_value(&args, "--socket");
    let approval_session = flag_value(&args, "--session");
    let grants = flag_values(&args, "--grant");

    // `--embedded` / `--host-bundle-id` export to the environment rather
    // than threading through `Command`: all consumers read
    // `cua_driver_core::embedded_mode()` and children inherit the mode.
    if args.iter().any(|a| a == "--embedded") {
        std::env::set_var(cua_driver_core::EMBEDDED_ENV, "1");
    }
    if let Some(id) = flag_value(&args, "--host-bundle-id") {
        std::env::set_var(cua_driver_core::HOST_BUNDLE_ID_ENV, id);
    }
    // Internal host/daemon lifetime contract. The daemon reads from a
    // dedicated inherited stdin pipe and shuts down on EOF. The core helper
    // additionally requires embedded mode, so this can never reinterpret an
    // ordinary MCP proxy's JSON-RPC stdin.
    if args.iter().any(|a| a == "--parent-liveness-stdio") {
        std::env::set_var(cua_driver_core::PARENT_LIVENESS_STDIN_ENV, "1");
    }

    // Strip cursor-overlay flags (and their values) to expose the subcommand.
    let mut positionals: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if VALUE_FLAGS.contains(&a) {
            i += 2; // skip flag + value
        } else if a.starts_with('-') {
            i += 1; // skip bare flag
        } else {
            positionals.push(a);
            i += 1;
        }
    }

    let expected_stop_pid = parse_expected_stop_pid(&args, positionals.first().copied());

    if matches!(positionals.first().copied(), None | Some("mcp")) {
        if let Some(flag) = serve_only_authorization_flag(&args) {
            eprintln!("cua-driver mcp does not accept {flag}; authorization flags belong to `cua-driver serve`.");
            if flag == "--no-automation-prompts" {
                eprintln!("Start `cua-driver serve --no-automation-prompts` before connecting MCP; an auto-started daemon does not enable this protection.");
            }
            eprintln!("For direct MCP authorization, use CUA_DRIVER_PERMISSION_MODE and the related CUA_DRIVER_* environment variables.");
            eprintln!("Otherwise start a configured daemon and connect with `cua-driver mcp --socket <path>`." );
            exit(64);
        }
    }

    if let Err(error) = check_options(&args, &positionals) {
        eprintln!("{error}");
        exit(64);
    }

    let mut pos = positionals.into_iter();
    match pos.next() {
        None => {
            // Bare `cua-driver` defaults to MCP, which reads JSON-RPC from
            // stdin forever. From a terminal that looks like a hang. If
            // stdin is a TTY (i.e. interactive shell, no client piping
            // stdio), surface a hint and exit. Piped / redirected stdin —
            // the normal MCP client case — falls through to MCP mode.
            // Explicit `cua-driver mcp` bypasses the check entirely.
            use std::io::IsTerminal as _;
            if std::io::stdin().is_terminal() {
                eprintln!("cua-driver: bare invocation defaults to the MCP server, which reads");
                eprintln!("JSON-RPC from stdin. From a terminal that looks like a hang.");
                eprintln!();
                eprintln!("You probably meant one of:");
                eprintln!("  cua-driver list-tools                           # available tools");
                eprintln!("  cua-driver status                               # check the daemon");
                eprintln!(
                    "  cua-driver connect                              # connect your agents"
                );
                eprintln!("  cua-driver --help                               # everything else");
                eprintln!();
                eprintln!("To run the MCP server explicitly (and pipe JSON-RPC by hand):");
                eprintln!("  cua-driver mcp");
                exit(0);
            }
            parse_mcp_command(&args, socket.clone(), grants.clone())
        }
        Some("mcp") => parse_mcp_command(&args, socket.clone(), grants.clone()),
        Some("list-tools") => Command::ListTools,
        Some("connect") => Command::Connect {
            clients: flag_values(&args, "--client"),
            dry_run: args.iter().any(|a| a == "--dry-run"),
            replace: args.iter().any(|a| a == "--replace"),
            json: args.iter().any(|a| a == "--json"),
        },
        Some("mcp-config") => Command::McpConfig {
            client: mcp_client,
            no_skills: args.iter().any(|a| a == "--no-skills"),
        },
        Some("serve") => Command::Serve {
            socket,
            pid_file: flag_value(&args, "--pid-file"),
            permission_mode: flag_value(&args, "--permission-mode"),
            dangerously_bypass_approvals: args
                .iter()
                .any(|a| a == "--dangerously-bypass-approvals"),
            capability_manifest: flag_value(&args, "--capability-manifest"),
            approve_capability_manifest: args.iter().any(|a| a == "--approve-capability-manifest"),
            // Bare flag — present anywhere on argv counts as "skip the gate".
            no_permissions_gate: args.iter().any(|a| a == "--no-permissions-gate"),
            no_automation_prompts: args.iter().any(|a| a == "--no-automation-prompts"),
            grants,
        },
        Some("stop") => Command::Stop {
            socket,
            expected_pid: expected_stop_pid,
        },
        Some("grant") => {
            let json = args.iter().any(|a| a == "--json");
            let browsers = flag_values(&args, "--browser");
            let ttl_values = flag_values(&args, "--ttl");
            if ttl_values.len() > 1 {
                eprintln!("grant accepts at most one --ttl <duration>");
                exit(64);
            }
            let ttl = ttl_values.into_iter().next();
            let subcommand = match pos.next().unwrap_or("status") {
                "status" => {
                    if let Some(extra) = pos.next() {
                        eprintln!("Unexpected argument '{extra}' for `grant status`");
                        exit(64);
                    }
                    if !browsers.is_empty() || ttl.is_some() {
                        eprintln!("`grant status` does not accept --browser or --ttl");
                        exit(64);
                    }
                    GrantSubcommand::Status
                }
                "existing-profile" => {
                    if let Some(extra) = pos.next() {
                        eprintln!("Unexpected argument '{extra}' for `grant existing-profile`");
                        exit(64);
                    }
                    GrantSubcommand::ExistingProfile { browsers, ttl }
                }
                "revoke" => {
                    let Some(grant_name) = pos.next() else {
                        eprintln!(
                            "grant revoke requires a grant name (for example: existing-profile)"
                        );
                        exit(64);
                    };
                    if let Some(extra) = pos.next() {
                        eprintln!("Unexpected argument '{extra}' for `grant revoke`");
                        exit(64);
                    }
                    if ttl.is_some() {
                        eprintln!("`grant revoke` does not accept --ttl");
                        exit(64);
                    }
                    GrantSubcommand::Revoke {
                        grant: grant_name.to_owned(),
                        browsers,
                    }
                }
                other => {
                    eprintln!(
                        "Unknown grant subcommand '{other}'. Valid: existing-profile, status, revoke"
                    );
                    exit(64);
                }
            };
            Command::Grant {
                subcommand,
                socket,
                json,
            }
        }
        Some("revoke") => {
            if let Some(extra) = pos.next() {
                eprintln!("Unexpected argument '{extra}' for `revoke`");
                exit(64);
            }
            let all = args.iter().any(|a| a == "--all");
            let json = args.iter().any(|a| a == "--json");
            let browsers = flag_values(&args, "--browser");
            if grants.len() > 1 {
                eprintln!("revoke accepts at most one --grant <name>");
                exit(64);
            }
            let grant = grants.into_iter().next();
            let selected = usize::from(all)
                + usize::from(approval_session.is_some())
                + usize::from(grant.is_some());
            if selected != 1 {
                eprintln!(
                    "revoke requires exactly one of --session <id>, --grant <name>, or --all"
                );
                exit(64);
            }
            if !browsers.is_empty() && grant.is_none() {
                eprintln!("revoke --browser can only be used together with --grant <name>");
                exit(64);
            }
            Command::Revoke {
                socket,
                session: approval_session,
                all,
                grant,
                browsers,
                json,
            }
        }
        Some("status") => Command::Status {
            socket,
            pid_file: flag_value(&args, "--pid-file"),
        },
        Some("sessions") => {
            let subcommand = pos.next().unwrap_or("list");
            if subcommand != "list" {
                eprintln!("Unknown sessions subcommand '{subcommand}'. Valid: list");
                exit(64);
            }
            Command::Sessions {
                json: args.iter().any(|arg| arg == "--json"),
                socket,
            }
        }
        Some("recording") => {
            let subcommand = pos.next().unwrap_or("status").to_string();
            let rest = recording_subcommand_args(&subcommand, &args, pos);
            Command::Recording {
                subcommand,
                args: rest,
                socket,
            }
        }
        Some("dump-docs") => {
            let pretty = args.iter().any(|a| a == "--pretty" || a == "-p");
            let doc_type = flag_value(&args, "--type").unwrap_or_else(|| "all".to_owned());
            Command::DumpDocs { pretty, doc_type }
        }
        Some("manifest") => {
            // Default to compact output to match other JSON-emitting commands
            // (`check-update --json`, `doctor --json`); `--pretty` is opt-in for
            // shell-debug use.
            let pretty = args.iter().any(|a| a == "--pretty" || a == "-p");
            Command::Manifest { pretty }
        }
        Some("update") => {
            let apply = args.iter().any(|a| a == "--apply");
            let json = args.iter().any(|a| a == "--json");
            Command::Update { apply, json }
        }
        Some("check-update") => {
            let json = args.iter().any(|a| a == "--json");
            let no_cache = args.iter().any(|a| a == "--no-cache");
            Command::CheckUpdate { json, no_cache }
        }
        Some("channel") => {
            let subcommand = pos.next().unwrap_or("status").to_owned();
            let value = pos.next().map(str::to_owned);
            if !matches!(subcommand.as_str(), "status" | "set") {
                eprintln!("Unknown channel subcommand '{subcommand}'. Valid: status, set");
                exit(64);
            }
            if subcommand == "set" && value.is_none() {
                eprintln!("Usage: cua-driver channel set <stable|nightly>");
                exit(64);
            }
            Command::Channel {
                subcommand,
                value,
                json: args.iter().any(|arg| arg == "--json"),
            }
        }
        // `diagnose` and `test` are older names of the same report.
        Some("doctor" | "diagnose" | "test") => {
            // `--json` switches to machine-readable output for scripting.
            // Bare flag — no value, position-independent.
            let json = args.iter().any(|a| a == "--json");
            let fix = args.iter().any(|a| a == "--fix");
            Command::Doctor { json, fix }
        }
        Some("permissions") => {
            let subcommand = pos.next().unwrap_or("status").to_string();
            if subcommand == "vnc" {
                let index = args
                    .iter()
                    .position(|value| value == "vnc")
                    .expect("vnc positional is present");
                Command::PermissionsVnc {
                    args: args[index + 1..].to_vec(),
                }
            } else {
                let json = args.iter().any(|a| a == "--json");
                Command::Permissions { subcommand, json }
            }
        }
        Some("config") => {
            let subcommand = pos.next().map(str::to_owned);
            let key = pos.next().map(str::to_owned);
            let value = pos.next().map(str::to_owned);
            Command::Config {
                subcommand,
                key,
                value,
                socket,
            }
        }
        Some("describe") => {
            let name = pos.next().unwrap_or("").to_string();
            Command::Describe(name)
        }
        Some("call") => {
            let tool = pos.next().unwrap_or("").to_string();
            // Differentiate "no positional arg" (fall back to stdin) from
            // "positional arg given but didn't parse as JSON" (surface the
            // error instead of silently falling back to stdin and letting
            // the tool's required-field validator emit a misleading
            // "missing field X" later). See #1637.
            //
            // The common cause of an unparseable positional arg is
            // PowerShell 5.1's native-command-arg quote-stripping on
            // multi-field JSON — `'{"a":1,"b":2}'` arrives as `{a:1,b:2}`
            // which serde_json rejects. The error message points users at
            // the stdin-pipe workaround.
            let json_args = match pos.next() {
                Some(s) => match serde_json::from_str(s) {
                    Ok(v) => Some(v),
                    Err(e) => {
                        eprintln!(
                            "error: positional JSON arg to 'cua-driver call' did not parse: {e}"
                        );
                        eprintln!("       received: {s}");
                        eprintln!();
                        eprintln!("hint: PowerShell 5.1 strips quotes around JSON field names in");
                        eprintln!("      multi-field args. Pipe the JSON via stdin instead:");
                        eprintln!(
                            "        '{{\"pid\":1234,\"window_id\":5678}}' | cua-driver call {}",
                            tool
                        );
                        eprintln!();
                        eprintln!("      Or use PowerShell 7+ (pwsh) which preserves the quotes.");
                        exit(2);
                    }
                },
                None => read_stdin_json(),
            };
            Command::Call {
                tool,
                json_args,
                screenshot_out_file,
                text: text_output,
                socket: socket.clone(),
            }
        }
        Some("telemetry") => match pos.next() {
            Some("install-event") => Command::Telemetry(TelemetryCommand::InstallEvent),
            Some("enable") => Command::Telemetry(TelemetryCommand::Enable),
            Some("disable") => Command::Telemetry(TelemetryCommand::Disable),
            Some("status") => Command::Telemetry(TelemetryCommand::Status {
                json: args.iter().any(|arg| arg == "--json"),
            }),
            Some("reset-id") => Command::Telemetry(TelemetryCommand::ResetId),
            Some("inspect") => {
                let event = pos.next().unwrap_or("").to_owned();
                if event.is_empty() {
                    eprintln!("Usage: cua-driver telemetry inspect <event> --json");
                    exit(64);
                }
                Command::Telemetry(TelemetryCommand::Inspect { event })
            }
            _ => {
                eprintln!("Usage: cua-driver telemetry {{enable|disable|status [--json]|reset-id|inspect <event> --json}}");
                exit(64);
            }
        },
        Some("autostart") => {
            // No `cua-driver autostart` (no subcommand) shortcut today —
            // every operation is destructive enough that we want the
            // user to be explicit about which one.
            let subcommand = pos.next().unwrap_or("").to_string();
            if subcommand.is_empty() {
                eprintln!("Usage: cua-driver autostart {{enable|disable|status|kick}}");
                exit(64);
            }
            Command::Autostart { subcommand }
        }
        Some("kwin-capture") => {
            let subcommand = pos.next().unwrap_or("status").to_owned();
            if !matches!(subcommand.as_str(), "status" | "on" | "off") {
                eprintln!(
                    "Usage: cua-driver kwin-capture {{status|on [--override-portal-deny]|off}}"
                );
                exit(64);
            }
            Command::KwinCapture {
                subcommand,
                override_portal_deny: args.iter().any(|arg| arg == "--override-portal-deny"),
            }
        }
        Some("skills") => {
            // Skills subcommand. Default is `status` so plain `cua-driver
            // skills` is a read-only probe — won't ever modify user state.
            let subcommand = pos.next().unwrap_or("status").to_string();
            // Pass through any other flags / args after the subcommand for
            // the verb's own parsing (e.g. `--force`, `--from main`,
            // `--agent claude-code`, `--local`, `--all`). Collect from `pos`
            // and dotted long-form flags from the raw args too.
            let mut flags: Vec<String> = pos.map(str::to_owned).collect();
            for a in &args {
                if a.starts_with("--") && !flags.contains(a) {
                    flags.push(a.clone());
                }
            }
            Command::Skills { subcommand, flags }
        }
        Some("perception") => {
            let index = args
                .iter()
                .position(|value| value == "perception")
                .expect("perception positional is present");
            Command::Perception {
                args: args[index + 1..].to_vec(),
            }
        }
        Some("cursor-theme") => {
            let index = args
                .iter()
                .position(|value| value == "cursor-theme")
                .expect("cursor-theme positional is present");
            Command::CursorTheme {
                args: args[index + 1..].to_vec(),
            }
        }
        Some("cursor") => match pos.next() {
            Some("motion") => match cursor_motion_args(&args) {
                Ok(json_args) => Command::Call {
                    tool: "set_agent_cursor".to_owned(),
                    json_args: Some(json_args),
                    screenshot_out_file,
                    text: text_output,
                    socket: socket.clone(),
                },
                Err(message) => {
                    eprintln!("error: {message}");
                    eprintln!("{CURSOR_MOTION_USAGE}");
                    exit(64);
                }
            },
            _ => {
                eprintln!("{CURSOR_MOTION_USAGE}");
                exit(64);
            }
        },
        Some(first) => {
            // Implicit call: unrecognised first positional → treat as tool name.
            // Same parse-error handling as the explicit `call` branch above. See #1637.
            let tool = first.to_string();
            let json_args = match pos.next() {
                Some(s) => match serde_json::from_str(s) {
                    Ok(v) => Some(v),
                    Err(e) => {
                        eprintln!(
                            "error: positional JSON arg to 'cua-driver {tool}' did not parse: {e}"
                        );
                        eprintln!("       received: {s}");
                        eprintln!();
                        eprintln!("hint: PowerShell 5.1 strips quotes around JSON field names in");
                        eprintln!("      multi-field args. Pipe the JSON via stdin instead:");
                        eprintln!(
                            "        '{{\"pid\":1234,\"window_id\":5678}}' | cua-driver {}",
                            tool
                        );
                        eprintln!();
                        eprintln!("      Or use PowerShell 7+ (pwsh) which preserves the quotes.");
                        exit(2);
                    }
                },
                None => read_stdin_json(),
            };
            Command::Call {
                tool,
                json_args,
                screenshot_out_file,
                text: text_output,
                socket: socket.clone(),
            }
        }
    }
}

const CURSOR_MOTION_USAGE: &str = "Usage: cua-driver cursor motion --session <label> [--style <name>] [--timing native|fitts|fixed|relaxed|steady|calm|deliberate] [--effects trail=on,glow=off,...] [--glide-ms <ms>]";

/// Build `set_agent_cursor` arguments from `cua-driver cursor motion`
/// flags. Effects take `on`, `off` or `default` (the style's own choice).
fn cursor_motion_args(args: &[String]) -> Result<serde_json::Value, String> {
    let mut out = serde_json::Map::new();
    let session = flag_value(args, "--session")
        .filter(|value| !value.is_empty())
        .ok_or("cursor motion needs --session <label>")?;
    if let Some(style) = flag_value(args, "--style") {
        let parsed: cua_driver_contract::CursorMotionStyle =
            serde_json::from_value(style.clone().into()).map_err(|_| {
                format!(
                    "unknown style `{style}`; expected one of {}",
                    cua_driver_contract::CursorMotionStyle::ALL
                        .map(cua_driver_contract::CursorMotionStyle::as_str)
                        .join(", ")
                )
            })?;
        out.insert("style".into(), parsed.as_str().into());
    }
    if let Some(timing) = flag_value(args, "--timing") {
        let parsed: cua_driver_contract::CursorMotionTiming =
            serde_json::from_value(timing.clone().into()).map_err(|_| {
                format!(
                    "unknown timing `{timing}`; expected one of {}",
                    cua_driver_contract::CursorMotionTiming::ALL
                        .map(cua_driver_contract::CursorMotionTiming::as_str)
                        .join(", ")
                )
            })?;
        out.insert("timing".into(), parsed.as_str().into());
    }
    if let Some(effects) = flag_value(args, "--effects") {
        let mut map = serde_json::Map::new();
        for entry in effects.split(',').filter(|entry| !entry.trim().is_empty()) {
            let (name, value) = entry
                .split_once('=')
                .ok_or_else(|| format!("effect `{entry}` must look like name=on|off|default"))?;
            let name = name.trim();
            if !matches!(name, "trail" | "glow" | "magnet" | "ripple" | "squish") {
                return Err(format!(
                    "unknown effect `{name}`; expected trail, glow, magnet, ripple or squish"
                ));
            }
            let value = match value.trim() {
                "on" | "true" => serde_json::Value::Bool(true),
                "off" | "false" => serde_json::Value::Bool(false),
                "default" => serde_json::Value::Null,
                other => {
                    return Err(format!(
                        "effect `{name}` takes on, off or default, got `{other}`"
                    ))
                }
            };
            map.insert(name.to_owned(), value);
        }
        out.insert("effects".into(), map.into());
    }
    if let Some(ms) = flag_value(args, "--glide-ms") {
        let ms: f64 = ms
            .parse()
            .map_err(|_| format!("--glide-ms takes a number of milliseconds, got `{ms}`"))?;
        out.insert("glide_duration_ms".into(), ms.into());
    }
    Ok(serde_json::json!({"session":session,"motion":out}))
}

/// Commands that parse their own arguments and reject unknown options there.
const SELF_PARSING_COMMANDS: &[&str] = &["perception", "cursor-theme"];

/// Options a command accepts that its `cli_docs_json` entry does not list.
/// `(command, option, takes_value)`.
const UNLISTED_OPTIONS: &[(&str, &str, bool)] = &[
    // Internal embedded-host lifetime contract (`EmbeddedCuaDriverHost`).
    ("serve", "--parent-liveness-stdio", false),
    // Earlier spelling of the live surface, accepted silently.
    ("mcp", "--live", false),
    // Direct MCP owns a runtime and reads these through `CursorConfig`.
    ("mcp", "--no-overlay", false),
    ("mcp", "--glide-ms", true),
    ("mcp", "--dwell-ms", true),
    ("mcp", "--idle-hide-ms", true),
];

/// Reject any option the selected command does not take. The accepted set is
/// the command's `cli_docs_json` entry (the table `--help` and the generated
/// reference render), merged along the subcommand path, plus
/// `UNLISTED_OPTIONS`. Without this, a misspelled option was skipped and the
/// command ran as if it were absent (#4698).
fn check_options(args: &[String], positionals: &[&str]) -> Result<(), String> {
    // These get only the words after their own name, so nothing before it
    // is read by anyone.
    if let Some(command) = positionals
        .first()
        .filter(|command| SELF_PARSING_COMMANDS.contains(command))
    {
        let before = args.iter().position(|arg| arg == command).unwrap_or(0);
        return check_against(&args[..before], &[], command, command);
    }
    let docs = cli_docs_json();
    fn find<'a>(nodes: &'a serde_json::Value, name: &str) -> Option<&'a serde_json::Value> {
        nodes.as_array()?.iter().find(|node| node["name"] == name)
    }
    // Bare `cua-driver` runs MCP, and an unknown first word is a tool name.
    let first = positionals.first().copied();
    let root = match first {
        None => "mcp",
        Some(word) if find(&docs["commands"], word).is_some() => word,
        Some(_) => "call",
    };
    let Some(root_node) = find(&docs["commands"], root) else {
        return Ok(());
    };
    let mut help_path = vec![root];
    let mut nodes = vec![root_node];
    for word in positionals.iter().skip(1) {
        let current = nodes[nodes.len() - 1];
        let Some(child) = find(&current["subcommands"], word) else {
            break;
        };
        help_path.push(word);
        nodes.push(child);
    }
    // `channel --json` runs `channel status`, so it takes that one's options.
    if let [only] = nodes.as_slice() {
        if let Some(default) = only["default_subcommand"].as_str() {
            nodes.extend(find(&only["subcommands"], default));
        }
    }

    let mut accepted: Vec<(String, bool)> = UNLISTED_OPTIONS
        .iter()
        .filter(|(command, _, _)| *command == root)
        .map(|(_, option, takes_value)| ((*option).to_owned(), *takes_value))
        .collect();
    for node in &nodes {
        for (key, takes_value) in [("options", true), ("flags", false)] {
            for option in node[key].as_array().into_iter().flatten() {
                if let Some(name) = option["name"].as_str() {
                    accepted.push((format!("--{name}"), takes_value));
                }
                if let Some(short) = option["short_name"].as_str() {
                    accepted.push((format!("-{short}"), takes_value));
                }
            }
        }
    }

    let command = help_path.join(" ");
    let shown = match first {
        Some(tool) if root == "call" && tool != "call" => tool,
        _ => &command,
    };
    check_against(args, &accepted, shown, &command)
}

/// Check every option in `args` against `accepted` (`(option, takes_value)`).
/// Errors name `shown` and point at `cua-driver <help> --help`.
fn check_against(
    args: &[String],
    accepted: &[(String, bool)],
    shown: &str,
    help: &str,
) -> Result<(), String> {
    // A lone `-` or a number is a value, never an option. A value that starts
    // with `-` otherwise has to be written `--option=-value`, so a value
    // option can never swallow the option after it.
    let is_value = |arg: &str| !arg.starts_with('-') || arg == "-" || arg.parse::<f64>().is_ok();
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        index += 1;
        // macOS LaunchServices may add a process serial number,
        // `-psn_<high>_<low>`, to an app launch.
        let serial_number = arg.strip_prefix("-psn_").is_some_and(|serial| {
            serial.split_once('_').is_some_and(|(high, low)| {
                [high, low]
                    .iter()
                    .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
            })
        });
        if is_value(arg) || serial_number {
            continue;
        }
        let (name, inline_value) = match arg.split_once('=') {
            Some((name, _)) if name.starts_with("--") => (name, true),
            _ => (arg, false),
        };
        match accepted.iter().find(|(option, _)| option == name) {
            Some((_, true)) if !inline_value && !args.get(index).is_some_and(|v| is_value(v)) => {
                return Err(format!("cua-driver {shown}: option '{arg}' needs a value."));
            }
            Some((_, true)) if !inline_value => index += 1,
            Some((_, true)) => {}
            Some((_, false)) if !inline_value => {}
            _ => {
                return Err(format!(
                    "cua-driver {shown}: unknown option '{arg}'. Run `cua-driver {help} --help` for the options it takes."
                ));
            }
        }
    }
    Ok(())
}

fn parse_expected_stop_pid(args: &[String], command: Option<&str>) -> Option<u32> {
    let raw = flag_value(args, "--expected-pid")?;
    if command != Some("stop") {
        eprintln!("--expected-pid is valid only with `cua-driver stop`");
        exit(64);
    }
    match raw.parse::<u32>() {
        Ok(pid) if pid != 0 => Some(pid),
        _ => {
            eprintln!("--expected-pid requires a positive integer PID");
            exit(64);
        }
    }
}

/// Return the value of `--flag value` from argv, or `None`.
fn flag_value(args: &[String], flag: &str) -> Option<String> {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == flag {
            return it.next().cloned();
        }
        // Also handle --flag=value form.
        if let Some(rest) = a.strip_prefix(flag) {
            if let Some(val) = rest.strip_prefix('=') {
                return Some(val.to_owned());
            }
        }
    }
    None
}

/// Return every value of a repeatable `--flag value` or `--flag=value`.
fn flag_values(args: &[String], flag: &str) -> Vec<String> {
    let mut values = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let argument = &args[index];
        if argument == flag {
            if let Some(value) = args.get(index + 1) {
                values.push(value.clone());
            }
            index += 2;
            continue;
        }
        if let Some(value) = argument
            .strip_prefix(flag)
            .and_then(|rest| rest.strip_prefix('='))
        {
            values.push(value.to_owned());
        }
        index += 1;
    }
    values
}

/// Print all tools in the registry, one per line: `name: first sentence`.
pub fn run_list_tools(tools_list: &serde_json::Value) {
    // Sort alphabetically by name to match Swift's
    // `ListToolsCommand.run()` `tools.sorted(by: { $0.name < $1.name })`.
    let mut entries = tools_list
        .get("tools")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    entries.sort_by_key(|tool| tool.get("name").and_then(serde_json::Value::as_str));
    for tool in entries {
        let Some(name) = tool.get("name").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let description = tool
            .get("description")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let summary = first_sentence(description);
        if summary.is_empty() {
            println!("{name}");
        } else {
            println!("{name}: {summary}");
        }
    }
}

/// Print a tool's full description and JSON input schema.
/// Exits 64 (EX_USAGE) if the tool is unknown.
pub fn run_describe(tools_list: &serde_json::Value, name: &str) {
    let tools = tools_list
        .get("tools")
        .and_then(serde_json::Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    match tools
        .iter()
        .find(|tool| tool.get("name").and_then(serde_json::Value::as_str) == Some(name))
    {
        None => {
            eprintln!("Unknown tool: {name}");
            eprintln!("Available tools:");
            // Sort alphabetically to match Swift's `printUnknownTool`
            // (`registry.allTools.map(\.name).sorted()`).
            let mut names = tools
                .iter()
                .filter_map(|tool| tool.get("name").and_then(serde_json::Value::as_str))
                .collect::<Vec<_>>();
            names.sort();
            for n in names {
                eprintln!("  {n}");
            }
            exit(64);
        }
        Some(tool) => {
            let description = tool
                .get("description")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            println!("name: {name}");
            if !description.is_empty() {
                print!("\ndescription:\n{description}");
                if !description.ends_with('\n') {
                    println!();
                }
            }
            print!("\ninput_schema:\n");
            let input_schema = tool
                .get("inputSchema")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({"type": "object"}));
            let pretty = serde_json::to_string_pretty(&input_schema)
                .unwrap_or_else(|_| input_schema.to_string());
            println!("{pretty}");
        }
    }
}

/// Launch the release or local app through LaunchServices so the daemon uses
/// the matching TCC identity and namespace.
/// the daemon under `LaunchServices` (so it inherits the bundle's
/// TCC attribution), then poll the socket for up to `timeout_secs`
/// seconds. Returns Err with a diagnostic message if `open` failed
/// or the daemon never came up.
///
/// Mirror of Swift `MCPCommand.launchDaemonViaOpen` +
/// `waitForDaemon`. Split into one Rust function because we don't
/// need the post-launch probe separation Swift has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchDaemonErrorKind {
    Failed,
    Timeout,
}

/// Closed, content-free reason a daemon launch failed or timed out. It is
/// the only extra detail MCP start-up telemetry carries; no paths, errors or
/// other text ever cross into it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // Some reasons are platform-specific.
pub enum LaunchDaemonReason {
    /// `/usr/bin/open` could not be started.
    ExecFailed,
    /// The app bundle is not at the expected path.
    AppBundleMissing,
    /// `open` ran but exited with an error (LaunchServices refused).
    OpenExitedNonzero,
    /// The daemon never created its socket in time.
    SocketNeverAppeared,
    /// The socket exists but nothing answered in time.
    SocketNotAnswering,
    /// The driver's own executable path could not be found.
    ExecutableUnavailable,
    /// Starting the daemon process failed.
    SpawnFailed,
    /// The macOS LaunchAgent is installed but not loaded.
    LaunchAgentNotLoaded,
    /// A launch grant was requested, but the LaunchAgent starts the daemon.
    LaunchAgentIgnoresGrants,
}

impl LaunchDaemonReason {
    pub const fn telemetry_value(self) -> &'static str {
        match self {
            Self::ExecFailed => "exec_failed",
            Self::AppBundleMissing => "app_bundle_missing",
            Self::OpenExitedNonzero => "open_exited_nonzero",
            Self::SocketNeverAppeared => "socket_never_appeared",
            Self::SocketNotAnswering => "socket_not_answering",
            Self::ExecutableUnavailable => "executable_unavailable",
            Self::SpawnFailed => "spawn_failed",
            Self::LaunchAgentNotLoaded => "launch_agent_not_loaded",
            Self::LaunchAgentIgnoresGrants => "launch_agent_ignores_grants",
        }
    }
}

/// Why a timed-out launch produced no daemon: no socket at all, or a socket
/// nobody answers on.
fn timeout_reason(socket_path: &str) -> LaunchDaemonReason {
    if std::path::Path::new(socket_path).exists() {
        LaunchDaemonReason::SocketNotAnswering
    } else {
        LaunchDaemonReason::SocketNeverAppeared
    }
}

#[derive(Debug)]
pub struct LaunchDaemonError {
    pub kind: LaunchDaemonErrorKind,
    pub reason: LaunchDaemonReason,
    message: String,
}

impl std::fmt::Display for LaunchDaemonError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for LaunchDaemonError {}

fn wait_for_daemon_listening(socket_path: &str, timeout_secs: u64) -> bool {
    use std::time::{Duration, Instant};

    // 100ms tick matches Swift's `usleep(100_000)`.
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    while Instant::now() < deadline {
        if crate::serve::is_daemon_listening(socket_path) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

#[cfg(target_os = "macos")]
pub fn launch_daemon_and_wait(
    socket_path: &str,
    timeout_secs: u64,
    grants: &[String],
) -> Result<(), LaunchDaemonError> {
    use std::process::{Command as Cmd, Stdio};

    // Starting the installed LaunchAgent keeps its `serve` flags; opening the
    // bundle would start a second daemon in the default mode.
    if socket_path == crate::serve::default_socket_path()
        && restart_managed_daemon_if_present(grants)?
    {
        if wait_for_daemon_listening(socket_path, timeout_secs) {
            return Ok(());
        }
        return Err(LaunchDaemonError {
            kind: LaunchDaemonErrorKind::Timeout,
            reason: timeout_reason(socket_path),
            message: format!(
                "started the {} LaunchAgent, but the daemon did not appear on {socket_path} \
             within {timeout_secs}s",
                launch_agent_label()
            ),
        });
    }

    // Forward `--socket <path>` to the relaunched daemon when the caller
    // passed a non-default socket via `cua-driver mcp --socket /path`.
    // Without this the daemon would listen on `default_socket_path()`,
    // and the proxy would block forever waiting for a daemon on the
    // user-supplied path that never comes up. Only added when the path
    // actually differs from the default, so the common case keeps the
    // shorter `open` argv (and matches Swift's invocation byte-for-byte).
    let app_name = crate::bundle::app_name();
    let cli_name = crate::bundle::cli_name();
    let app_path = crate::bundle::app_bundle_path();
    let pass_socket = socket_path != crate::serve::default_socket_path();
    // Launch the resolved bundle by path rather than `-a <name>`: when more
    // than one copy is registered (for example `/Applications` and
    // `~/Applications`), LaunchServices may otherwise pick a different copy
    // than the one this CLI belongs to, with different TCC grants.
    let open_args = daemon_launch_arguments(&app_path, socket_path, grants);
    let status = Cmd::new("/usr/bin/open")
        // `-n` forces a new instance: CuaDriver.app might already be
        // running from a previous MCP session, and without `-n`, `open
        // -a` would re-use it and drop our `--args serve`, leaving no
        // daemon up. `-g` keeps the new instance backgrounded —
        // LSUIElement=true in Info.plist already does this but the
        // flag makes it explicit and matches Swift's invocation.
        .args(&open_args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    let status = status.map_err(|error| LaunchDaemonError {
        kind: LaunchDaemonErrorKind::Failed,
        reason: LaunchDaemonReason::ExecFailed,
        message: format!("failed to exec `/usr/bin/open`: {error}"),
    })?;

    if !status.success() {
        return Err(LaunchDaemonError {
            kind: LaunchDaemonErrorKind::Failed,
            reason: if std::path::Path::new(&app_path).exists() {
                LaunchDaemonReason::OpenExitedNonzero
            } else {
                LaunchDaemonReason::AppBundleMissing
            },
            message: format!(
                "launching `{app_path}` exited {:?}{}. Check that {app_name} is installed \
             at that path, then run `{cli_name} permissions grant`.",
                status.code(),
                if pass_socket {
                    format!(" (socket {socket_path})")
                } else {
                    String::new()
                },
            ),
        });
    }

    // Poll the UDS until the daemon answers a probe or we time out.
    if wait_for_daemon_listening(socket_path, timeout_secs) {
        return Ok(());
    }

    Err(LaunchDaemonError {
        kind: LaunchDaemonErrorKind::Timeout,
        reason: timeout_reason(socket_path),
        message: format!(
            "daemon did not appear on {socket_path} within {timeout_secs}s. If this \
         is the first launch, grant Accessibility + Screen Recording to \
         {app_name}.app in System Settings and retry."
        ),
    })
}

#[cfg(not(target_os = "macos"))]
pub fn launch_daemon_and_wait(
    socket_path: &str,
    timeout_secs: u64,
    grants: &[String],
) -> Result<(), LaunchDaemonError> {
    let executable = std::env::current_exe().map_err(|error| LaunchDaemonError {
        kind: LaunchDaemonErrorKind::Failed,
        reason: LaunchDaemonReason::ExecutableUnavailable,
        message: format!("current Cua Driver executable is unavailable: {error}"),
    })?;
    let managed = socket_path == crate::serve::default_socket_path()
        && restart_managed_daemon_if_present(&executable);
    if !managed {
        let arguments = daemon_process_arguments(socket_path, grants);
        cua_driver_core::process::ManagedChild::builder()
            .detached()
            .spawn(&executable, &arguments)
            .map_err(|error| LaunchDaemonError {
                kind: LaunchDaemonErrorKind::Failed,
                reason: LaunchDaemonReason::SpawnFailed,
                message: format!("failed to launch {} serve: {error}", executable.display()),
            })?;
    }

    if wait_for_daemon_listening(socket_path, timeout_secs) {
        return Ok(());
    }
    Err(LaunchDaemonError {
        kind: LaunchDaemonErrorKind::Timeout,
        reason: timeout_reason(socket_path),
        message: format!("daemon did not appear on {socket_path} within {timeout_secs}s"),
    })
}

fn daemon_process_arguments(socket_path: &str, grants: &[String]) -> Vec<String> {
    let mut args = vec!["serve".to_owned()];
    if socket_path != crate::serve::default_socket_path() {
        args.extend(["--socket".to_owned(), socket_path.to_owned()]);
    }
    for grant in grants {
        args.extend(["--grant".to_owned(), grant.clone()]);
    }
    args
}

#[cfg(target_os = "windows")]
fn restart_managed_daemon_if_present(executable: &std::path::Path) -> bool {
    use std::process::{Command as Cmd, Stdio};
    let task = crate::bundle::autostart_task_name();
    let exists = Cmd::new("schtasks.exe")
        .args(["/Query", "/TN", task])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    exists
        && Cmd::new(executable)
            .args(["autostart", "kick"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
}

#[cfg(target_os = "linux")]
fn restart_managed_daemon_if_present(_executable: &std::path::Path) -> bool {
    use std::process::{Command as Cmd, Stdio};
    let unit = if crate::bundle::is_local_installation() {
        "cua-driver-local.service"
    } else {
        "cua-driver.service"
    };
    let exists = Cmd::new("systemctl")
        .args(["--user", "is-enabled", unit])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    exists
        && Cmd::new("systemctl")
            .args(["--user", "restart", unit])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
}

/// Labels from the operate guide and `install-local.sh --autostart`.
#[cfg(target_os = "macos")]
fn launch_agent_label() -> &'static str {
    if crate::bundle::is_local_installation() {
        "com.trycua.cua-driver-local"
    } else {
        "com.trycua.cua-driver"
    }
}

/// `Ok(false)` only when no agent is installed. An agent that is installed but
/// not loaded is refused rather than loaded, so `launchctl unload` keeps the
/// daemon off.
#[cfg(target_os = "macos")]
fn restart_managed_daemon_if_present(grants: &[String]) -> Result<bool, LaunchDaemonError> {
    use std::process::{Command as Cmd, Stdio};
    let launchctl = |args: &[&str]| {
        Cmd::new("/bin/launchctl")
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    };
    let label = launch_agent_label();
    let uid = rustix::process::getuid().as_raw();
    let service = format!("gui/{uid}/{label}");
    if launchctl(&["print", &service]) {
        // The agent's daemon takes its own `serve` arguments, so a grant
        // passed here would be silently dropped.
        if !grants.is_empty() {
            return Err(LaunchDaemonError {
                kind: LaunchDaemonErrorKind::Failed,
                reason: LaunchDaemonReason::LaunchAgentIgnoresGrants,
                message: format!(
                    "the {label} LaunchAgent starts the daemon with its own `serve` arguments, \
                     so `--grant {}` cannot apply; add it to the agent's ProgramArguments instead",
                    grants.join(" --grant ")
                ),
            });
        }
        // Without `-k`, a daemon that is still starting is left alone.
        if launchctl(&["kickstart", &service]) {
            return Ok(true);
        }
        // Opening the app instead would start a second daemon beside the agent.
        return Err(LaunchDaemonError {
            kind: LaunchDaemonErrorKind::Failed,
            reason: LaunchDaemonReason::SpawnFailed,
            message: format!(
                "`launchctl kickstart {service}` failed; run `launchctl print {service}` \
                 to see why the {label} LaunchAgent cannot start"
            ),
        });
    }
    let plist = std::env::var_os("HOME").map(|home| {
        std::path::PathBuf::from(home)
            .join("Library/LaunchAgents")
            .join(format!("{label}.plist"))
    });
    match plist {
        Some(plist) if plist.is_file() => Err(LaunchDaemonError {
            kind: LaunchDaemonErrorKind::Failed,
            reason: LaunchDaemonReason::LaunchAgentNotLoaded,
            message: format!(
                "the {label} LaunchAgent is installed but not loaded; run \
                 `launchctl load \"$HOME/Library/LaunchAgents/{label}.plist\"` to start the daemon"
            ),
        }),
        _ => Ok(false),
    }
}

#[cfg(target_os = "macos")]
fn daemon_launch_arguments(app: &str, socket_path: &str, grants: &[String]) -> Vec<String> {
    let mut args = vec![
        "-n".to_owned(),
        "-g".to_owned(),
        app.to_owned(),
        "--args".to_owned(),
    ];
    args.extend(daemon_process_arguments(socket_path, grants));
    args
}

/// Run the MCP proxy path: ensure a daemon is up (spawning via
/// `open` if needed), then `crate::proxy::run_proxy` against its
/// socket. Builds its own tokio runtime — same shape as the other
/// `run_*` helpers in this file that own their event loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // Some outcomes are platform-specific.
pub enum McpDaemonStartup {
    AlreadyRunning,
    Launched,
    LaunchFailed,
    LaunchTimeout,
    Unreachable,
    UnsupportedRelaunch,
}

impl McpDaemonStartup {
    pub const fn telemetry_value(self) -> &'static str {
        match self {
            Self::AlreadyRunning => "already_running",
            Self::Launched => "launched",
            Self::LaunchFailed => "launch_failed",
            Self::LaunchTimeout => "launch_timeout",
            Self::Unreachable => "unreachable",
            Self::UnsupportedRelaunch => "unsupported_relaunch",
        }
    }
}

pub fn run_mcp_via_daemon_proxy<F>(
    socket: Option<String>,
    grants: &[String],
    text_only: bool,
    on_startup: F,
) -> anyhow::Result<()>
where
    F: FnOnce(McpDaemonStartup, bool, &'static str),
{
    // The UIAccess helper is a daemon-internal privilege boundary. Public MCP
    // clients always enter through the canonical service authorization path;
    // they must never select the helper merely because its pipe exists.
    let socket_path = socket.unwrap_or_else(crate::serve::default_socket_path);

    ensure_mcp_daemon(&socket_path, grants, on_startup)?;
    run_mcp_runtime(crate::proxy::run_proxy(socket_path, text_only, grants))
}

/// Short IPC timeout for stale-daemon version/session inspection and shutdown
/// requests so MCP startup never hangs behind a wedged daemon.
const STALE_DAEMON_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Maximum wait for an idle stale daemon to release its socket (or be replaced
/// by a newer launchd-managed instance) after accepting a shutdown request.
const STALE_DAEMON_STOP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
struct StaleDaemonInfo {
    driver_version: String,
    pid: u32,
    embedded: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum StaleDaemonDecision {
    Restart { previous_version: String, pid: u32 },
    Skip { reason: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StaleDaemonStop {
    Stopped,
    AlreadyReplaced,
}

#[derive(Debug)]
enum StaleDaemonRestart {
    Restarted {
        previous_version: String,
    },
    Skipped {
        reason: String,
    },
    RestartStartFailed {
        previous_version: String,
        error: anyhow::Error,
    },
}

fn active_session_count_from_value(result: &serde_json::Value) -> anyhow::Result<usize> {
    let sessions = result
        .get("sessions")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("sessions_list response omitted sessions array"))?;
    let reported_count = result
        .get("count")
        .and_then(serde_json::Value::as_u64)
        .map(usize::try_from)
        .transpose()
        .map_err(|_| anyhow::anyhow!("sessions_list count overflow"))?;
    Ok(match reported_count {
        Some(count) => count.max(sessions.len()),
        None => sessions.len(),
    })
}

fn read_daemon_active_session_count(
    socket_path: &str,
    timeout: std::time::Duration,
) -> anyhow::Result<usize> {
    let response = cua_driver_core::daemon::send_request_with_timeout(
        socket_path,
        &cua_driver_core::daemon::DaemonRequest {
            method: "sessions_list".to_owned(),
            name: None,
            args: None,
            session_id: None,
            observation_origin: Some(cua_driver_core::daemon::ToolObservationOrigin::Direct),
            client_kind: None,
        },
        timeout,
    )?;
    if !response.ok {
        anyhow::bail!(
            "{}",
            response
                .error
                .unwrap_or_else(|| "sessions_list request failed".to_owned())
        );
    }
    let result = response
        .result
        .ok_or_else(|| anyhow::anyhow!("sessions_list response omitted result"))?;
    active_session_count_from_value(&result)
}

#[allow(clippy::too_many_arguments)]
fn evaluate_stale_daemon_restart(
    explicit_socket: bool,
    embedded: bool,
    can_auto_restart: bool,
    cli_version: &str,
    read_metadata: impl FnOnce() -> anyhow::Result<StaleDaemonInfo>,
    read_active_sessions: impl FnOnce() -> anyhow::Result<usize>,
    preflight_blocker: impl FnOnce() -> Option<String>,
) -> StaleDaemonDecision {
    if explicit_socket {
        return StaleDaemonDecision::Skip {
            reason: "explicit --socket was provided; leaving the running daemon untouched"
                .to_owned(),
        };
    }
    if embedded {
        return StaleDaemonDecision::Skip {
            reason: "embedded mode does not auto-restart the host daemon".to_owned(),
        };
    }
    if !can_auto_restart {
        return StaleDaemonDecision::Skip {
            reason:
                "automatic daemon restart is only supported on macOS; restart the daemon manually"
                    .to_owned(),
        };
    }
    let metadata = match read_metadata() {
        Ok(metadata) => metadata,
        Err(error) => {
            return StaleDaemonDecision::Skip {
                reason: format!("could not inspect daemon metadata ({error})"),
            };
        }
    };
    if metadata.embedded {
        return StaleDaemonDecision::Skip {
            reason: "running daemon is in embedded mode; leaving it untouched".to_owned(),
        };
    }
    if metadata.pid <= 1 {
        return StaleDaemonDecision::Skip {
            reason: format!(
                "running daemon reported an invalid pid ({}); leaving it untouched",
                metadata.pid
            ),
        };
    }
    if !crate::version_check::is_newer(cli_version, &metadata.driver_version) {
        return StaleDaemonDecision::Skip {
            reason: format!(
                "running daemon version {} is not older than CLI version {cli_version}",
                metadata.driver_version
            ),
        };
    }
    let active_sessions = match read_active_sessions() {
        Ok(count) => count,
        Err(error) => {
            return StaleDaemonDecision::Skip {
                reason: format!(
                    "could not verify active sessions on daemon {} ({error})",
                    metadata.driver_version
                ),
            };
        }
    };
    if active_sessions > 0 {
        return StaleDaemonDecision::Skip {
            reason: format!(
                "daemon version {} has {active_sessions} active session(s); leaving it untouched",
                metadata.driver_version
            ),
        };
    }
    if let Some(blocker) = preflight_blocker() {
        return StaleDaemonDecision::Skip {
            reason: format!(
                "cannot auto-restart daemon version {}: {blocker}",
                metadata.driver_version
            ),
        };
    }
    StaleDaemonDecision::Restart {
        previous_version: metadata.driver_version,
        pid: metadata.pid,
    }
}

#[cfg(target_os = "macos")]
fn restart_preflight_blocker(grants: &[String]) -> Option<String> {
    use std::process::{Command as Cmd, Stdio};

    let label = launch_agent_label();
    let uid = rustix::process::getuid().as_raw();
    let service = format!("gui/{uid}/{label}");
    let loaded = Cmd::new("/bin/launchctl")
        .args(["print", &service])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if loaded {
        if !grants.is_empty() {
            return Some(format!(
                "the {label} LaunchAgent starts the daemon with its own arguments and cannot preserve `--grant` on auto-restart"
            ));
        }
        return None;
    }
    let plist_installed = std::env::var_os("HOME").is_some_and(|home| {
        std::path::PathBuf::from(home)
            .join("Library/LaunchAgents")
            .join(format!("{label}.plist"))
            .is_file()
    });
    if plist_installed {
        return Some(format!(
            "the {label} LaunchAgent is installed but not loaded"
        ));
    }
    let app_path = crate::bundle::app_bundle_path();
    if !std::path::Path::new(&app_path).exists() {
        return Some(format!(
            "{}.app is not installed at {app_path}",
            crate::bundle::app_name()
        ));
    }
    None
}

#[cfg(not(target_os = "macos"))]
fn restart_preflight_blocker(_grants: &[String]) -> Option<String> {
    Some("automatic daemon restart is only supported on macOS".to_owned())
}

fn send_shutdown_if_pid(
    socket_path: &str,
    expected_pid: u32,
) -> anyhow::Result<cua_driver_core::daemon::DaemonResponse> {
    cua_driver_core::daemon::send_request_with_timeout(
        socket_path,
        &cua_driver_core::daemon::DaemonRequest {
            method: "shutdown_if_pid".to_owned(),
            name: None,
            args: Some(serde_json::json!({"expected_pid": expected_pid})),
            session_id: None,
            observation_origin: None,
            client_kind: None,
        },
        STALE_DAEMON_PROBE_TIMEOUT,
    )
}

fn send_shutdown(socket_path: &str) -> anyhow::Result<cua_driver_core::daemon::DaemonResponse> {
    cua_driver_core::daemon::send_request_with_timeout(
        socket_path,
        &cua_driver_core::daemon::DaemonRequest {
            method: "shutdown".to_owned(),
            name: None,
            args: None,
            session_id: None,
            observation_origin: None,
            client_kind: None,
        },
        STALE_DAEMON_PROBE_TIMEOUT,
    )
}

fn daemon_endpoint_released(socket_path: &str, expected_pid: u32) -> Option<StaleDaemonStop> {
    use cua_driver_core::daemon::DaemonPresence;
    match cua_driver_core::daemon::probe_presence(socket_path) {
        DaemonPresence::Serving { pid, .. } if pid == expected_pid => None,
        DaemonPresence::Serving { .. } => Some(StaleDaemonStop::AlreadyReplaced),
        DaemonPresence::Starting { .. } => None,
        DaemonPresence::Absent | DaemonPresence::Stale { .. } => {
            #[cfg(unix)]
            {
                match cua_driver_core::ipc::try_connect_unix(socket_path) {
                    Ok(_) => None,
                    Err(err)
                        if matches!(
                            err.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                        ) =>
                    {
                        Some(StaleDaemonStop::Stopped)
                    }
                    Err(_) => None,
                }
            }
            #[cfg(not(unix))]
            {
                if crate::serve::is_daemon_listening(socket_path) {
                    None
                } else {
                    Some(StaleDaemonStop::Stopped)
                }
            }
        }
    }
}

fn wait_for_daemon_stopped_or_replaced(
    socket_path: &str,
    expected_pid: u32,
    timeout: std::time::Duration,
) -> anyhow::Result<StaleDaemonStop> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Some(outcome) = daemon_endpoint_released(socket_path, expected_pid) {
            return Ok(outcome);
        }
        if std::time::Instant::now() >= deadline {
            anyhow::bail!("daemon (pid {expected_pid}) did not release socket within {timeout:?}");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

fn stop_stale_daemon(
    socket_path: &str,
    expected_pid: u32,
    timeout: std::time::Duration,
) -> anyhow::Result<StaleDaemonStop> {
    anyhow::ensure!(
        expected_pid > 1,
        "refusing to stop invalid daemon pid {expected_pid}"
    );
    match send_shutdown_if_pid(socket_path, expected_pid) {
        Ok(response) if response.ok => {
            wait_for_daemon_stopped_or_replaced(socket_path, expected_pid, timeout)
        }
        Ok(response) => {
            let message = response
                .error
                .unwrap_or_else(|| "daemon shutdown request failed".to_owned());
            if message.contains("daemon pid mismatch") {
                return Ok(StaleDaemonStop::AlreadyReplaced);
            }
            if message.contains("Unknown method") {
                // Older daemons without `shutdown_if_pid`: re-verify the same PID
                // is still serving before requesting a graceful IPC shutdown.
                match cua_driver_core::daemon::probe_presence(socket_path) {
                    cua_driver_core::daemon::DaemonPresence::Serving { pid, .. }
                        if pid == expected_pid => {}
                    cua_driver_core::daemon::DaemonPresence::Serving { .. } => {
                        return Ok(StaleDaemonStop::AlreadyReplaced);
                    }
                    _ => {
                        return wait_for_daemon_stopped_or_replaced(
                            socket_path,
                            expected_pid,
                            timeout,
                        );
                    }
                }
                let fallback = send_shutdown(socket_path)?;
                if !fallback.ok {
                    anyhow::bail!(
                        "{}",
                        fallback
                            .error
                            .unwrap_or_else(|| "daemon shutdown request failed".to_owned())
                    );
                }
                return wait_for_daemon_stopped_or_replaced(socket_path, expected_pid, timeout);
            }
            anyhow::bail!("{message}");
        }
        Err(error) => {
            if let Some(outcome) = daemon_endpoint_released(socket_path, expected_pid) {
                return Ok(outcome);
            }
            Err(error)
        }
    }
}

fn try_restart_stale_daemon(
    socket_path: &str,
    explicit_socket: bool,
    embedded: bool,
    grants: &[String],
) -> StaleDaemonRestart {
    let decision = evaluate_stale_daemon_restart(
        explicit_socket,
        embedded,
        cfg!(target_os = "macos"),
        env!("CARGO_PKG_VERSION"),
        || {
            let response = cua_driver_core::daemon::send_request_with_timeout(
                socket_path,
                &cua_driver_core::daemon::DaemonRequest::metadata(),
                STALE_DAEMON_PROBE_TIMEOUT,
            )?;
            let metadata = response.into_metadata()?;
            Ok(StaleDaemonInfo {
                driver_version: metadata.driver_version,
                pid: metadata.pid,
                embedded: metadata.embedded,
            })
        },
        || read_daemon_active_session_count(socket_path, STALE_DAEMON_PROBE_TIMEOUT),
        || restart_preflight_blocker(grants),
    );
    let (previous_version, pid) = match decision {
        StaleDaemonDecision::Restart {
            previous_version,
            pid,
        } => (previous_version, pid),
        StaleDaemonDecision::Skip { reason } => return StaleDaemonRestart::Skipped { reason },
    };
    if let Err(error) = stop_stale_daemon(socket_path, pid, STALE_DAEMON_STOP_TIMEOUT) {
        return StaleDaemonRestart::Skipped {
            reason: format!(
                "could not cleanly stop stale daemon version {previous_version} ({error})"
            ),
        };
    }
    if let Err(error) = ensure_mcp_daemon(socket_path, grants, |_, _, _| {}) {
        return StaleDaemonRestart::RestartStartFailed {
            previous_version,
            error,
        };
    }
    StaleDaemonRestart::Restarted { previous_version }
}

async fn resolve_packed_mcp_proxy<ProxyFut, RestartFut, LegacyFut>(
    grant: crate::live::Grant,
    cli_name: &str,
    cli_version: &str,
    mut proxy_once: impl FnMut(crate::live::Grant) -> ProxyFut,
    probe_and_restart: impl FnOnce() -> RestartFut,
    run_legacy: impl FnOnce() -> LegacyFut,
) -> anyhow::Result<()>
where
    ProxyFut: std::future::Future<Output = anyhow::Result<crate::live::ProxyOutcome>>,
    RestartFut: std::future::Future<Output = anyhow::Result<StaleDaemonRestart>>,
    LegacyFut: std::future::Future<Output = anyhow::Result<()>>,
{
    match proxy_once(grant).await? {
        crate::live::ProxyOutcome::Completed => return Ok(()),
        crate::live::ProxyOutcome::Unsupported => {}
    }

    let fallback_reason = match probe_and_restart().await? {
        StaleDaemonRestart::Restarted { previous_version } => {
            eprintln!(
                "{cli_name}: restarted idle stale daemon ({previous_version} < {cli_version}); retrying packed MCP mode."
            );
            match proxy_once(grant).await? {
                crate::live::ProxyOutcome::Completed => return Ok(()),
                crate::live::ProxyOutcome::Unsupported => format!(
                    "restarted daemon (was {previous_version}) still lacks packed MCP support; ensure the installed daemon matches CLI version {cli_version}"
                ),
            }
        }
        StaleDaemonRestart::Skipped { reason } => reason,
        StaleDaemonRestart::RestartStartFailed {
            previous_version,
            error,
        } => {
            return Err(error.context(format!(
                "stopped stale daemon ({previous_version}) to enable packed MCP, but failed to start replacement daemon"
            )));
        }
    };

    anyhow::ensure!(
        grant == crate::live::Grant::default(),
        "cannot preserve the live grant on this daemon, please restart it"
    );
    eprintln!(
        "{cli_name}: running daemon does not support packed MCP ({fallback_reason}); falling back to legacy MCP proxy."
    );
    run_legacy().await
}

/// Negotiate the live surface with the daemon so TCC attribution and
/// ScreenCaptureKit stay inside the signed macOS app. Only a confirmed
/// unversioned peer uses the old packed stream or registry proxy. When using
/// the default global daemon socket on macOS and an idle older daemon lacks
/// packed support, cleanly restart it once via IPC shutdown before falling
/// back to the legacy proxy.
pub fn run_packed_mcp_via_daemon_proxy<F>(
    socket: Option<String>,
    grants: &[String],
    grant: crate::live::Grant,
    on_startup: F,
) -> anyhow::Result<()>
where
    F: FnOnce(McpDaemonStartup, bool, &'static str),
{
    let explicit_socket = socket.is_some();
    let socket_path = socket.unwrap_or_else(crate::serve::default_socket_path);
    ensure_mcp_daemon(&socket_path, grants, on_startup)?;
    run_mcp_runtime(async move {
        let proxy_socket = socket_path.clone();
        let restart_socket = socket_path.clone();
        let restart_grants = grants.to_vec();
        let embedded = cua_driver_core::embedded_mode();
        resolve_packed_mcp_proxy(
            grant,
            crate::bundle::cli_name(),
            env!("CARGO_PKG_VERSION"),
            move |grant| {
                let socket_path = proxy_socket.clone();
                async move { crate::live::proxy(&socket_path, grant).await }
            },
            move || async move {
                tokio::task::spawn_blocking(move || {
                    try_restart_stale_daemon(
                        &restart_socket,
                        explicit_socket,
                        embedded,
                        &restart_grants,
                    )
                })
                .await
                .map_err(anyhow::Error::from)
            },
            move || crate::proxy::run_proxy(socket_path, false, grants),
        )
        .await
    })
}

/// Check that every `--grant` requested by the caller is already active on a
/// running daemon. Fails closed when the daemon is unreachable, omits
/// `launch_grants` (older daemon), or lacks any requested grant.
fn verify_running_daemon_grants(
    socket_path: &str,
    requested: &[String],
    read_active: impl FnOnce() -> anyhow::Result<Option<std::collections::BTreeSet<String>>>,
) -> anyhow::Result<()> {
    use cua_driver_core::authorization::{launch_grant_cli_name, normalize_launch_grant};

    let mut needed = std::collections::BTreeSet::new();
    for grant in requested {
        let canonical = normalize_launch_grant(grant).map_err(anyhow::Error::msg)?;
        needed.insert(canonical);
    }
    let active = match read_active() {
        Ok(Some(active)) => active,
        Ok(None) => anyhow::bail!(
            "--grant configures a newly launched runtime and the daemon already listening on \
             {socket_path} did not report active launch_grants; run `cua-driver stop` and restart \
             it with the same --grant option"
        ),
        Err(error) => anyhow::bail!(
            "--grant configures a newly launched runtime and could not verify active grants on \
             the daemon already listening on {socket_path} ({error}); run `cua-driver stop` and \
             restart it with the same --grant option"
        ),
    };
    let missing: Vec<&str> = needed
        .iter()
        .copied()
        .filter(|grant| !active.contains(*grant))
        .map(launch_grant_cli_name)
        .collect();
    if !missing.is_empty() {
        let flags = missing
            .iter()
            .map(|grant| format!("--grant {grant}"))
            .collect::<Vec<_>>()
            .join(" ");
        anyhow::bail!(
            "daemon already listening on {socket_path} is missing requested grant(s): {}; \
             --grant configures a newly launched runtime and cannot modify it. Run \
             `cua-driver stop` and restart it with `{flags}`",
            missing.join(", ")
        );
    }
    Ok(())
}

/// Use the same endpoint, grant and embedded-host rules on startup and recovery.
pub(crate) fn ensure_mcp_daemon(
    socket_path: &str,
    grants: &[String],
    on_startup: impl FnOnce(McpDaemonStartup, bool, &'static str),
) -> anyhow::Result<()> {
    for grant in grants {
        cua_driver_core::authorization::normalize_launch_grant(grant)
            .map_err(anyhow::Error::msg)?;
    }
    let mut on_startup = Some(on_startup);
    let already_running = crate::serve::is_daemon_listening(socket_path);
    if already_running && !grants.is_empty() {
        let result = verify_running_daemon_grants(socket_path, grants, || {
            cua_driver_core::daemon::request_authorization_status(socket_path)
                .map(|status| cua_driver_core::authorization::launch_grants_from_status(&status))
        });
        if let Err(error) = result {
            if let Some(on_startup) = on_startup.take() {
                on_startup(McpDaemonStartup::AlreadyRunning, false, "none");
            }
            return Err(error);
        }
    }
    let mut daemon = McpDaemonStartup::AlreadyRunning;
    if !already_running {
        // Never replace an embedded host's TCC identity by launching the
        // standalone CuaDriver.app daemon.
        if cua_driver_core::embedded_mode() {
            if let Some(on_startup) = on_startup.take() {
                on_startup(McpDaemonStartup::Unreachable, false, "none");
            }
            anyhow::bail!(
                "no Cua Driver daemon listening on {socket_path}. Start one with \
                 `cua-driver serve --socket {socket_path}` and retry. Embedded hosts \
                 must spawn `cua-driver serve --embedded` before starting the MCP proxy."
            );
        }
        #[cfg(target_os = "macos")]
        {
            let app_name = crate::bundle::app_name();
            eprintln!(
                "{}: mcp launched without {app_name}.app's TCC grants; \
                 auto-launching the installed {app_name}.app daemon \
                 and proxying MCP requests through it.",
                crate::bundle::cli_name()
            );
        }
        if !cfg!(target_os = "macos") {
            if let Some(on_startup) = on_startup.take() {
                on_startup(McpDaemonStartup::UnsupportedRelaunch, false, "none");
            }
            anyhow::bail!(
                "no Cua Driver daemon listening on {socket_path}. Start one in \
                     your interactive session — on Windows run \
                     `cua-driver autostart enable && cua-driver autostart kick`; \
                     on Linux run `cua-driver serve &` in the user's session. \
                     Then re-run `cua-driver mcp`."
            );
        }
        if let Err(error) = launch_daemon_and_wait(socket_path, 10, grants) {
            if let Some(on_startup) = on_startup.take() {
                on_startup(
                    if error.kind == LaunchDaemonErrorKind::Timeout {
                        McpDaemonStartup::LaunchTimeout
                    } else {
                        McpDaemonStartup::LaunchFailed
                    },
                    false,
                    error.reason.telemetry_value(),
                );
            }
            return Err(error.into());
        }
        daemon = McpDaemonStartup::Launched;
    }

    if let Some(on_startup) = on_startup.take() {
        on_startup(daemon, true, "none");
    }

    Ok(())
}

pub(crate) fn run_mcp_runtime<T>(future: impl std::future::Future<Output = T>) -> T {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let result = rt.block_on(future);
    // Tokio stdin can leave an uncancellable blocking read on shutdown.
    rt.shutdown_background();
    result
}

/// Emit a stable, machine-readable JSON description of the cua-driver CLI
/// surface — subcommands, their args, the canonical MCP invocation, version.
///
/// The shape is purely additive — `schema_version` is bumped on breaking
/// changes; new fields appear without a bump. Designed so downstream
/// consumers (Hermes, Claude Code, future SDKs) can drop their hardcoded
/// `_CUA_DRIVER_ARGS = ["mcp"]` and read the canonical invocation from the
/// binary itself.
///
/// Mirrors the read-only inspection shape of `dump-docs` and `mcp-config`.
pub fn run_manifest(pretty: bool) {
    let manifest = build_manifest();
    let out = if pretty {
        serde_json::to_string_pretty(&manifest).unwrap_or_else(|_| manifest.to_string())
    } else {
        manifest.to_string()
    };
    println!("{out}");
}

fn manifest_feature_flags(
    target_is_linux: bool,
    portal_input_enabled: bool,
    portal_capture_enabled: bool,
) -> (bool, bool, bool) {
    (
        target_is_linux,
        target_is_linux && portal_input_enabled,
        target_is_linux && portal_capture_enabled,
    )
}

/// Build the JSON manifest document. Pure function — surfaced separately
/// from `run_manifest` so tests can introspect the shape without going
/// through stdout.
pub fn build_manifest() -> serde_json::Value {
    // Resolve the binary path the way `run_mcp_config` already does so the
    // emitted `mcp_invocation.command` is the actually-runnable path, not
    // a bare "cua-driver" the caller has to resolve.
    let binary = std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(str::to_owned))
        .unwrap_or_else(|| "cua-driver".to_owned());

    let (wayland_native, portal_input, portal_capture) = manifest_feature_flags(
        cfg!(target_os = "linux"),
        cfg!(feature = "portal-input"),
        cfg!(feature = "portal-capture"),
    );

    serde_json::json!({
        // `schema_version` is bumped only on a breaking change to the
        // manifest shape itself. Additive field changes don't bump it.
        // Consumers branch on this when reading the document.
        "schema_version": "1",
        "binary_version": env!("CARGO_PKG_VERSION"),
        "binary_path": binary,
        // A release version cannot prove which optional Linux features were
        // compiled into this artifact. Downstream hosts use this additive,
        // machine-readable map to decide whether native Wayland may be
        // auto-enabled safely.
        "features": {
            "wayland_native": wayland_native,
            "portal_input": portal_input,
            "portal_capture": portal_capture,
        },
        // Programmatic MCP wrappers (for example Hermes's `CuaDriverBackend`)
        // discover their launch argv here and inspect `tools/list` for the
        // per-action tool schemas (`click`, `get_window_state`,
        // `bring_to_front`, `element_token`, `delivery_mode`). Pass
        // `--legacy-mcp` so both regular (direct) and embedded (`--socket`)
        // wrapper sessions keep receiving the full tool registry without a
        // client patch, while LLM MCP clients (`cua-driver mcp` via
        // `mcp-config`) get the packed `apps` + `computer` surface.
        "mcp_invocation": {
            "command": binary,
            "args": ["mcp", "--legacy-mcp"]
        },
        // Subcommand catalog — keep in sync with `parse_command` above.
        // `args` is a hint shape for consumers; the canonical source is
        // `--help` text. Each entry follows the same JSON shape so the
        // consumer can render uniformly.
        "subcommands": [
            { "name": "mcp",
              "description": "Run the MCP stdio server: direct runtime on Windows/Linux, app-daemon proxy on macOS, or explicit service with --socket.",
              "args": [
                  { "name": "--socket", "type": "string", "description": "Select an explicit daemon socket or named-pipe endpoint." },
                  { "name": "--direct", "type": "flag", "description": "Own the runtime in the MCP process; on macOS this explicitly accepts host TCC attribution. Mutually exclusive with --socket." },
                  { "name": "--embedded", "type": "flag", "description": "Declare embedding-host mode. Without --direct, requires the host's private service through --socket instead of auto-launching the standalone app." },
                  { "name": "--text-only", "type": "flag", "description": "Never send image content to this MCP client: request tools without screenshots and replace any remaining image block with a text note." },
                  { "name": "--host-bundle-id", "type": "string", "description": "Advisory host bundle id label echoed in check_permissions output." },
                  { "name": "--grant", "type": "repeatable-string", "description": "Pre-authorize a residual standard-mode boundary for a newly launched runtime. Supported value: existing-profile." },
                  { "name": "--pid", "type": "string", "description": "Serve only the live computer tool, locked to this process." },
                  { "name": "--allow-foreground", "type": "flag", "description": "Allow app focus and browser activation while keeping background input." },
                  { "name": "--image-format", "type": "string", "description": "Default packed MCP screenshot format (png or jpeg)." },
                  { "name": "--image-quality", "type": "number", "description": "Default packed MCP JPEG quality (1 to 95)." },
                  { "name": "--foreground", "type": "flag", "description": "Allow explicit app focus, foreground input and screen crops." },
                  { "name": "--legacy-mcp", "type": "flag", "description": "List the full registry, including the individual browser tools." }
              ] },
            { "name": "serve",
              "description": "Run the long-lived daemon — backs the proxy/auto-relaunch path on macOS and the autostart Session 1+ daemon on Windows.",
              "args": [
                  { "name": "--socket", "type": "string", "description": "Override the listen socket path." },
                  { "name": "--permission-mode", "type": "string", "description": "Immutable daemon authorization mode: standard, bounded, or unrestricted." },
                  { "name": "--grant", "type": "repeatable-string", "description": "Pre-authorize a residual standard-mode boundary. Supported value: existing-profile." },
                  { "name": "--dangerously-bypass-approvals", "type": "flag", "description": "Select unrestricted mode and acknowledge its risk." },
                  { "name": "--capability-manifest", "type": "string", "description": "Optional narrow-only tool/resource ceiling; required in bounded mode." },
                  { "name": "--approve-capability-manifest", "type": "flag", "description": "Trusted-launcher confirmation that the exact capability manifest was reviewed." },
                  { "name": "--no-permissions-gate", "type": "flag", "description": "Skip the macOS TCC first-launch gate." },
                  { "name": "--no-automation-prompts", "type": "flag", "description": "Refuse scripting actions without granted macOS Automation consent." },
                  { "name": "--embedded", "type": "flag", "description": "Run embedded inside a host app: inherit the host's TCC grants, never prompt or relaunch. Also CUA_DRIVER_EMBEDDED=1." },
                  { "name": "--host-bundle-id", "type": "string", "description": "Advisory host bundle id label echoed in check_permissions output." }
              ] },
            { "name": "stop",
              "description": "Stop a running daemon by sending it a shutdown request.",
              "args": [ { "name": "--socket", "type": "string", "description": "Override the daemon socket path." } ] },
            { "name": "grant",
              "description": "Manage live, in-memory runtime grants on a running daemon without restarting.",
              "args": [
                  { "name": "subcommand", "type": "positional-string", "description": "existing-profile | status | revoke. Default: status." },
                  { "name": "--browser", "type": "repeatable-string", "description": "Scope or revoke specific Chromium browsers (chrome, chromium, edge, brave, arc, helium, vivaldi, opera, dia, or all when granting)." },
                  { "name": "--ttl", "type": "string", "description": "Optional expiry duration (1s to 24h, for example 30m or 2h) for existing-profile." },
                  { "name": "--json", "type": "flag", "description": "Emit machine-readable JSON output." },
                  { "name": "--socket", "type": "string", "description": "Override the daemon socket path." }
              ] },
            { "name": "revoke",
              "description": "Revoke one session, one active grant, or every live authorization scope without minting new authority.",
              "args": [
                  { "name": "--session", "type": "string", "description": "Exact session id to stop and revoke." },
                  { "name": "--grant", "type": "string", "description": "Active grant name to revoke (for example existing-profile)." },
                  { "name": "--browser", "type": "repeatable-string", "description": "With --grant, revoke only specific Chromium browser(s)." },
                  { "name": "--all", "type": "flag", "description": "Stop and revoke every live session and active grant." },
                  { "name": "--json", "type": "flag", "description": "Emit machine-readable JSON output." },
                  { "name": "--socket", "type": "string", "description": "Override the daemon socket path." }
              ] },
            { "name": "status",
              "description": "Report daemon status (running / not / unhealthy).",
              "args": [ { "name": "--socket", "type": "string", "description": "Override the daemon socket path." } ] },
            { "name": "sessions",
              "description": "List content-free lifecycle summaries for sessions owned by the daemon runtime.",
              "args": [
                  { "name": "subcommand", "type": "positional-string", "description": "Only: list. Default: list." },
                  { "name": "--json", "type": "flag", "description": "Emit the machine-readable session summary." },
                  { "name": "--socket", "type": "string", "description": "Override the daemon socket path." }
              ] },
            { "name": "list-tools",
              "description": "Print the canonical tool name + one-line summary for every registered MCP tool.",
              "args": [] },
            { "name": "describe",
              "description": "Print a single tool's full description + JSON input schema.",
              "args": [ { "name": "tool", "type": "positional-string", "description": "Tool name." } ] },
            { "name": "call",
              "description": "Invoke a single tool through the required running daemon.",
              "args": [
                  { "name": "tool", "type": "positional-string", "description": "Tool name." },
                  { "name": "json-args", "type": "positional-json", "description": "Tool input JSON (or read from stdin)." },
                  { "name": "--screenshot-out-file", "type": "string", "description": "Write image content to this path instead of emitting base64." },
                  { "name": "--text", "type": "flag", "description": "Print the result's text content instead of its structured JSON." },
                  { "name": "--socket", "type": "string", "description": "Override the required daemon socket path." }
              ] },
            { "name": "connect",
              "description": "Connect Claude Code, Codex, Cursor and Factory Droid to Cua Driver: add it to each agent that is installed and install the skill pack. Safe to run again.",
              "args": [
                  { "name": "--client", "type": "string", "description": "Connect only this agent (claude, codex, cursor or droid). Repeat for several. Default: every agent found." },
                  { "name": "--dry-run", "type": "flag", "description": "Show what would be connected without changing anything." },
                  { "name": "--replace", "type": "flag", "description": "Switch an agent that uses another Cua Driver, such as the one inside Cua Spaces, to this one." },
                  { "name": "--json", "type": "flag", "description": "Emit machine-readable output." }
              ] },
            { "name": "mcp-config",
              "description": "Print client-specific connection guidance (MCP config where supported) and, with --client, install the skill pack for that agent.",
              "args": [
                  { "name": "--client", "type": "string", "description": "One of: claude, codex, cursor, hermes, antigravity, openclaw, opencode, pi, prime-agent, qwen, droid, zcode, deepseek-harness. Omit for the generic snippet." },
                  { "name": "--no-skills", "type": "flag", "description": "With --client, do not install the cua-driver skill pack for that agent." }
              ] },
            { "name": "manifest",
              "description": "Emit this machine-readable description of the CLI surface.",
              "args": [ { "name": "--pretty", "type": "flag", "description": "Pretty-print the JSON." } ] },
            { "name": "recording",
              "description": "Recording sub-API: start | stop | status | render.",
              "args": [
                  { "name": "subcommand", "type": "positional-string", "description": "One of: start, stop, status, render. Default: status." },
                  { "name": "--socket", "type": "string", "description": "Override the daemon socket path." }
              ] },
            { "name": "dump-docs",
              "description": "Dump every registered tool's docs as one document (markdown by default, JSON with --type json).",
              "args": [
                  { "name": "--pretty", "type": "flag", "description": "Pretty-print." },
                  { "name": "--type", "type": "string", "description": "Output type." }
              ] },
            { "name": "update",
              "description": "Check GitHub for a newer release; with --apply, download and install via the canonical installer.",
              "args": [
                  { "name": "--apply", "type": "flag", "description": "Apply the update." },
                  { "name": "--json", "type": "flag", "description": "Emit the structured check payload." }
              ] },
            { "name": "check-update",
              "description": "Read-only release-check verb (mirror of the check_for_update MCP tool).",
              "args": [
                  { "name": "--json", "type": "flag", "description": "Emit the structured check payload." },
                  { "name": "--no-cache", "type": "flag", "description": "Force a fresh GitHub round-trip." }
              ] },
            { "name": "channel",
              "description": "Inspect or persist the stable/nightly release channel.",
              "args": [
                  { "name": "subcommand", "type": "positional-string", "description": "status | set. Default: status." },
                  { "name": "channel", "type": "positional-string", "description": "stable | nightly (required for set)." },
                  { "name": "--json", "type": "flag", "description": "Emit machine-readable channel state." }
              ] },
            { "name": "doctor",
              "description": "Self-diagnose probes for runtime prerequisites (permissions, accessibility, capture, etc.).",
              "args": [
                  { "name": "--json", "type": "flag", "description": "Machine-readable doctor report." },
                  { "name": "--fix", "type": "flag", "description": "macOS: make LaunchServices forget every other copy of CuaDriver.app (no files are deleted)." }
              ] },
            { "name": "test",
              "description": "Alias of `doctor`.",
              "args": [
                  { "name": "--json", "type": "flag", "description": "Machine-readable doctor report." }
              ] },
            { "name": "diagnose",
              "description": "Alias of `doctor`.",
              "args": [
                  { "name": "--json", "type": "flag", "description": "Machine-readable doctor report." }
              ] },
            { "name": "permissions",
              "description": "Inspect / raise TCC permission grants (macOS).",
              "args": [
                  { "name": "subcommand", "type": "positional-string", "description": "status | grant | vnc shot <out.png> | vnc click <x> <y> --label <text> | vnc type-env <NAME>" },
                  { "name": "--json", "type": "flag", "description": "Machine-readable payload." },
                  { "name": "--server", "type": "string", "description": "vnc: the Mac's Screen Sharing server, host[:port]. Default $CUA_VNC_SERVER." },
                  { "name": "--label", "type": "string", "description": "vnc click: what the click approves, written to the approval log." }
              ] },
            { "name": "config",
              "description": "Read / write the persistent driver config.",
              "args": [
                  { "name": "subcommand", "type": "positional-string", "description": "show | get | set | reset" },
                  { "name": "key", "type": "positional-string", "description": "Config key (for get/set)." },
                  { "name": "value", "type": "positional-string", "description": "Config value (for set)." },
                  { "name": "--socket", "type": "string", "description": "Override the daemon socket path." }
              ] },
            { "name": "telemetry",
              "description": "Inspect or change content-free telemetry and its pseudonymous installation identity.",
              "args": [
                  { "name": "subcommand", "type": "positional-string", "description": "enable | disable | status | reset-id | inspect" },
                  { "name": "event", "type": "positional-string", "description": "Fixed event name for inspect." },
                  { "name": "--json", "type": "flag", "description": "Emit machine-readable status or inspection output." }
              ] },
            { "name": "cursor-theme",
              "description": "Validate, compile, inspect, preview, install, list or remove a local cursor theme (trusted local authoring).",
              "args": [
                  { "name": "subcommand", "type": "positional-string", "description": "validate | build | inspect | preview | install | list | uninstall" },
                  { "name": "path", "type": "positional-string", "description": "Source .lottie archive, compiled .cua-theme artifact, or theme id (uninstall)." },
                  { "name": "--output", "type": "string", "description": "Output path (build, preview)." },
                  { "name": "--development", "type": "flag", "description": "Allow the reserved com.example development namespace (validate, build)." },
                  { "name": "--json", "type": "flag", "description": "Emit machine-readable JSON (inspect, list)." }
              ] },
            { "name": "cursor",
              "description": "Set a session cursor's motion style, timing and effects through set_agent_cursor.",
              "args": [
                  { "name": "subcommand", "type": "positional-string", "description": "motion" },
                  { "name": "--session", "type": "string", "description": "Public label of the session that owns the cursor (required)." },
                  { "name": "--style", "type": "string", "description": "signature_arc | spring_settle | magnetic | comet_swoop | adaptive | classic" },
                  { "name": "--timing", "type": "string", "description": "native | fitts | fixed" },
                  { "name": "--effects", "type": "string", "description": "Comma-separated name=on|off|default for trail, glow, magnet, ripple, squish." },
                  { "name": "--glide-ms", "type": "string", "description": "Move duration in milliseconds for fixed timing." },
                  { "name": "--socket", "type": "string", "description": "Override the daemon socket path." }
              ] },
            { "name": "autostart",
              "description": "Platform-native auto-start so `cua-driver serve` comes up on every logon.",
              "args": [ { "name": "subcommand", "type": "positional-string", "description": "enable | disable | status | kick" } ] },
            { "name": "kwin-capture",
              "description": "Turn exact KWin window capture and activation on or off without a restart (Linux).",
              "args": [
                  { "name": "subcommand", "type": "positional-string", "description": "status | on | off. Default: status." },
                  { "name": "--override-portal-deny", "type": "flag", "description": "With on: ignore a screenshot Deny saved in the desktop portal." }
              ] },
            { "name": "skills",
              "description": "Manage the cua-driver agent skill pack (install / update / uninstall / status / path).",
              "args": [ { "name": "subcommand", "type": "positional-string", "description": "install | update | uninstall | status | path. Default: status." } ] },
            { "name": "perception",
              "description": "Install, inspect and remove the optional cua-perception worker, and parse a local PNG with it. A parse creates no Driver capture or action authority.",
              "args": [
                  { "name": "subcommand", "type": "positional-string", "description": "install | status | remove | parse." },
                  { "name": "version", "type": "positional-string", "description": "With install: the cua-perception release to install. Default: the release this Driver was built for." },
                  { "name": "--local", "type": "string", "description": "With install: a bundle archive or directory you built, installed without a signature check." },
                  { "name": "--image", "type": "string", "description": "With parse: local PNG path." },
                  { "name": "--capture", "type": "string", "description": "With parse: local capture source metadata JSON path." },
                  { "name": "--json", "type": "flag", "description": "With status: machine-readable output. Required by parse, which emits canonical visual-regions JSON with local-input provenance." }
              ] }
        ]
    })
}

/// The Hermes `~/.hermes/config.yaml` snippet: the `cua-driver` entry only,
/// indented to sit under the existing top-level `mcp_servers` mapping.
///
/// Hermes configs normally already have `mcp_servers`, and its loader rejects
/// a second top-level key of the same name, so the snippet never repeats the
/// key itself; the comment says to add it when the file has none. The command
/// is single-quoted so a Windows path's backslashes stay literal in YAML.
fn hermes_mcp_config_snippet(binary: &str) -> String {
    let command = binary.replace('\'', "''");
    format!(
        "# Hermes: add this entry under the existing top-level mcp_servers key in\n\
         # ~/.hermes/config.yaml, keeping its indentation. If the file has no\n\
         # mcp_servers key yet, add a line `mcp_servers:` above it first. Then\n\
         # run /reload-mcp inside Hermes.\n\
         \x20 cua-driver:\n\
         \x20   command: '{command}'\n\
         \x20   args: [mcp]\n"
    )
}

/// Print client-specific connection guidance (MCP config where supported).
///
/// `--client <name>` selects one of: claude, codex, cursor, hermes,
/// antigravity, openclaw, opencode, pi, prime-agent, qwen, droid, zcode,
/// deepseek-harness.
/// Omit for the generic JSON snippet.
///
/// A named client also gets the skill pack for its agent, because agents
/// connected over MCP rarely read the skill resource on their own. One line
/// on stderr (stdout stays the pasteable config) says where it went; pass
/// `no_skills` (`--no-skills`) to leave the agent's skills folder alone. Only a
/// failure to print the config exits nonzero: a skill pack that cannot be
/// installed is reported and does not fail the command.
pub fn run_mcp_config(client: Option<&str>, no_skills: bool) {
    let binary = std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(str::to_owned))
        .unwrap_or_else(|| "cua-driver".to_owned());

    match client {
        None | Some("") => {
            println!(
                r#"{{
  "mcpServers": {{
    "cua-driver": {{
      "command": "{binary}",
      "args": ["mcp"]
    }}
  }}
}}"#
            );
        }
        Some("claude") | Some("claude-code") => {
            // The server is registered as `cua-driver`, the same name every
            // other client uses (older versions used `cua-computer-use`;
            // `cua-driver connect` still recognises it). We emit `--scope user` so the entry lands in
            // `~/.claude.json` and is visible from every Claude Code
            // session regardless of cwd. Without it, `claude mcp add`
            // defaults to the per-project config (`<cwd>/.claude.json`),
            // which is the source of the "registered cua-driver but
            // Claude Code doesn't see it" surprise users hit.
            //
            // Why `add-json` instead of `add -- BIN --flag`? PowerShell's
            // native-command arg parser mangles long flags after a bare
            // `--`, so the canonical `claude mcp add NAME -- BIN mcp
            // --extra-flag` form errors with "unknown option …" on
            // Windows. `add-json` takes the whole config as one JSON
            // string, sidestepping the bare-dash issue.
            //
            // Why a per-OS escape on the JSON literal? PowerShell 5.1's
            // native-command arg passing strips the inner `"` characters
            // when crossing the PS → exe boundary unless they're
            // backslash-escaped inside the single-quoted literal. The
            // bash form keeps the raw quotes. The two escapings are
            // mutually exclusive — verified by piping each into the
            // other shell — so we emit per-host.
            //
            // Forward slashes in the binary path because Windows accepts
            // them and avoid backslash-soup inside the JSON literal.
            let normalised = binary.replace('\\', "/");
            let cfg = serde_json::json!({
                "command": normalised,
                "args": ["mcp"],
            });
            let json = cfg.to_string();
            #[cfg(windows)]
            let json = json.replace('"', "\\\"");
            println!("claude mcp add-json --scope user cua-driver '{}'", json);
        }
        Some("codex") => {
            println!("codex mcp add cua-driver -- {binary} mcp");
        }
        Some("cursor") => {
            println!(
                r#"{{
  "mcpServers": {{
    "cua-driver": {{
      "command": "{binary}",
      "args": ["mcp"],
      "type": "stdio"
    }}
  }}
}}"#
            );
        }
        Some("openclaw") => {
            println!(
                "openclaw mcp set cua-driver '{{\"command\":\"{binary}\",\"args\":[\"mcp\"]}}'"
            );
        }
        Some("opencode") => {
            let command = serde_json::to_string(&binary).expect("a string serializes");
            println!(
                r#"// add to "mcp.servers" in opencode.json (OpenCode V2):
// Native Wayland is on by default on Hyprland, GNOME, KDE, Sway and niri. To change that, add
// "environment": {{"CUA_DRIVER_RS_ENABLE_WAYLAND": "0"}} to turn it off, or "1" on another compositor.
{{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {{
    "servers": {{
      "cua-driver": {{
        "type": "local",
        "command": [{command}, "mcp"],
        "codemode": false,
        "disabled": false
      }}
    }}
  }}
}}"#
            );
        }
        Some("hermes") => {
            print!("{}", hermes_mcp_config_snippet(&binary));
        }
        Some("antigravity") | Some("gemini") => {
            // Google Antigravity CLI (the `agy` binary, successor to Gemini
            // CLI as of May 2026 — Gemini CLI support sunsets 2026-06-18 for
            // consumers per the developers.googleblog.com transition post)
            // has no `agy mcp add` subcommand: MCP servers are registered by
            // editing JSON directly. Both Antigravity CLI and Antigravity
            // IDE read from the SAME mcp_config.json at:
            //
            //   Unix:    ~/.gemini/config/mcp_config.json
            //   Windows: %USERPROFILE%\.gemini\config\mcp_config.json
            //
            // (Antigravity inherited the `.gemini` directory tree from the
            // old Gemini CLI install path on purpose — same config carries
            // over.) An additional CLI-only path at
            // ~/.gemini/antigravity-cli/mcp_config.json takes precedence
            // for CLI when present; we register at the shared path so the
            // IDE picks the same server up.
            //
            // Reload after edit: restart `agy` (Antigravity CLI has no
            // mid-session config-reload hook).
            //
            // The `gemini` client alias points at the same instructions
            // so anyone with old muscle memory typing `--client gemini`
            // gets the right (forward-compatible) config.
            let normalised = binary.replace('\\', "/");
            // Emit the full mcp_config.json envelope so the user can paste
            // it verbatim into a fresh file (or merge under "mcpServers" in
            // an existing one). Single pretty-printed JSON object keeps
            // both shapes — full file and merge fragment — useful.
            let full = serde_json::json!({
                "mcpServers": {
                    "cua-driver": {
                        "command": normalised,
                        "args": ["mcp"],
                    }
                }
            });
            let pretty = serde_json::to_string_pretty(&full).unwrap_or_else(|_| full.to_string());
            println!(
                "# Antigravity CLI (the `agy` binary) reads MCP server configs from:\n\
                 #   ~/.gemini/config/mcp_config.json   (Unix)\n\
                 #   %USERPROFILE%\\.gemini\\config\\mcp_config.json   (Windows)\n\
                 #\n\
                 # No `agy` subcommand for this — drop the JSON below into that file (or\n\
                 # merge under the existing top-level \"mcpServers\" object if it already\n\
                 # exists), then restart `agy` to pick up the change.\n\
                 #\n\
                 # The same file is shared with the Antigravity IDE.\n\
                 {pretty}",
            );
        }
        Some("pi") => {
            println!(
                "Pi (badlogic/pi-mono) does not support MCP natively — the author\n\
                 has stated MCP support will not be added for context-budget reasons.\n\n\
                 Use cua-driver as a plain CLI from inside Pi instead:\n\n\
                     {binary} list_apps\n\
                     {binary} click  '{{\"pid\": 1234, \"x\": 100, \"y\": 200}}'\n\
                     {binary} --help        # full tool catalog\n\n\
                 Each call is one-shot and returns JSON / text on stdout, which is\n\
                 exactly the shape Pi is designed around."
            );
        }
        Some("prime-agent") => {
            println!(
                "Prime Agent loads Agent Skills and can call cua-driver directly from its\n\
                 persistent IPython control environment. No MCP registration is required.\n\n\
                 Install and verify the Cua Driver skill pack:\n\n\
                     {binary} skills install\n\
                     {binary} skills status\n\n\
                 Then run /reload in Prime Agent (or start a new session) and ask it to\n\
                 use the Cua Driver skill. Use /skill:cua-driver to invoke it explicitly.\n\
                 The skill calls the cua-driver CLI with a snapshot/action/verify workflow."
            );
        }
        Some("qwen") | Some("qwen-code") => {
            // Qwen Code (Alibaba's open-source coding CLI, a Gemini-CLI fork).
            // Config: ~/.qwen/settings.json (user) or .qwen/settings.json
            // (project), top-level "mcpServers" keyed by name. It also ships a
            // CLI: `qwen mcp add <name> <command> [args...]`.
            println!("qwen mcp add cua-driver {binary} mcp");
        }
        Some("droid") | Some("factory") => {
            // Factory Droid CLI. Config: ~/.factory/mcp.json (user) or
            // .factory/mcp.json (folder/project), top-level "mcpServers" with
            // "type":"stdio". The CLI takes command+args as one quoted string.
            println!("droid mcp add cua-driver \"{binary} mcp\"");
        }
        Some("zcode") => {
            // ZCode by Z.ai (GLM coding harness) — a GUI app. MCP servers are
            // added in Settings -> MCP Servers -> New MCP Server (type: stdio),
            // or by pasting JSON under "Full configuration". No CLI and no
            // documented config-file path, so emit the JSON to paste. (Z.ai's
            // separate `zai` CLI does have `zai mcp add` — noted below.)
            let normalised = binary.replace('\\', "/");
            let full = serde_json::json!({
                "mcpServers": {
                    "cua-driver": {
                        "command": normalised,
                        "args": ["mcp"],
                        "type": "stdio",
                    }
                }
            });
            let pretty = serde_json::to_string_pretty(&full).unwrap_or_else(|_| full.to_string());
            println!(
                "# ZCode (Z.ai) is a GUI app — add via Settings -> MCP Servers ->\n\
                 # New MCP Server (type: stdio), or paste this under \"Full\n\
                 # configuration\". If you use Z.ai's `zai` CLI instead, run:\n\
                 #   zai mcp add cua-driver --transport stdio --command \"{binary}\" --args mcp\n\
                 {pretty}",
            );
        }
        Some("deepseek-harness") => {
            // DeepSeek Harness composes Cordis patch layers. A user layer is a
            // top-level YAML list; this inserts one generic MCP client row.
            // No skill-filesystem row: DSH's base bundle already mounts that
            // provider, and it scans ~/.agents/skills, where the pack lands.
            let command = binary.replace('\'', "''");
            println!("# DeepSeek Harness: append this entry to $DSH_HOME/cordis.patch.yml (every");
            println!("# profile) or $DSH_HOME/profiles/<profile>/cordis.patch.yml. DSH_HOME");
            println!("# defaults to ~/.dsh. The file is a YAML list of patches: keep the entries");
            println!("# already there, or replace a lone [] with this one.");
            println!("- insert:");
            println!("    - id: cua-driver");
            println!("      name: '@deepseek-ai/dsh-mcp-client'");
            println!("      config:");
            println!("        serverName: cua-driver");
            println!("        transport: stdio");
            println!("        command: '{command}'");
            println!("        args: [mcp]");
        }
        Some(other) => {
            eprintln!("Unknown client '{other}'. Valid: claude, codex, cursor, antigravity, openclaw, opencode, hermes, pi, prime-agent, qwen, droid, zcode, deepseek-harness.");
            exit(2);
        }
    }

    // A client that got past the match above is a known one.
    if let Some(client) = client.filter(|client| !client.is_empty()) {
        if !no_skills {
            if let Some(line) = crate::skills::install_for_client_line(client) {
                eprintln!("{line}");
            }
        }
    }
}

/// Why no command can be sent to `socket_path`, or `None` when a daemon that
/// speaks this CLI's contract serves it. One small exchange answers both.
fn daemon_problem(socket_path: &str, not_running: impl FnOnce() -> String) -> Option<String> {
    use crate::serve::{send_request, DaemonRequest, DaemonResponse};
    // Opening a pipe that has no instance retries for seconds, so look for
    // one first without consuming it.
    if cfg!(windows) && !crate::serve::is_daemon_listening(socket_path) {
        return Some(not_running());
    }
    let reply = send_request(socket_path, &DaemonRequest::metadata());
    if cfg!(not(windows)) && reply.is_err() {
        return Some(not_running());
    }
    cua_driver_sdk::check_daemon_metadata(
        socket_path,
        reply.and_then(DaemonResponse::into_metadata),
    )
    .err()
    .map(|error| format!("Cua Driver daemon on {socket_path} is incompatible: {error}"))
}

fn require_daemon(socket_path: &str, not_running: impl FnOnce() -> String) {
    if let Some(problem) = daemon_problem(socket_path, not_running) {
        eprintln!("{problem}");
        exit(1);
    }
}

#[cfg(all(test, unix))]
mod daemon_compatibility_tests {
    use super::daemon_problem;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    #[test]
    fn incompatible_daemon_is_refused_before_a_cli_action_can_dispatch() {
        let directory = cua_driver_testkit::socket_tempdir().unwrap();
        let socket = directory.path().join("driver.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut request_line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut request_line)
                .unwrap();
            let request: serde_json::Value = serde_json::from_str(&request_line).unwrap();
            assert_eq!(request["method"], "metadata");

            let mut metadata = cua_driver_core::daemon::current_daemon_metadata();
            metadata.contract_version = "incompatible-test-contract".into();
            let mut writer = stream;
            writeln!(
                writer,
                "{}",
                serde_json::json!({"ok": true, "result": metadata})
            )
            .unwrap();
        });

        let path = socket.to_str().unwrap();
        let error = daemon_problem(path, || unreachable!("a daemon answered")).unwrap();
        assert!(
            error.starts_with(&format!(
                "Cua Driver daemon on {path} is incompatible: invalid daemon response: \
                 incompatible daemon: contract version incompatible-test-contract"
            )),
            "{error}"
        );
        server.join().unwrap();
    }

    /// Answer each connection in turn with one line, and return the methods asked.
    fn daemon_answering(replies: Vec<String>) -> (String, std::thread::JoinHandle<Vec<String>>) {
        let directory = cua_driver_testkit::socket_tempdir().unwrap();
        let socket = directory.path().join("driver.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let path = socket.to_str().unwrap().to_owned();
        let server = std::thread::spawn(move || {
            let _directory = directory;
            replies
                .into_iter()
                .map(|reply| {
                    let (mut stream, _) = listener.accept().unwrap();
                    let mut line = String::new();
                    BufReader::new(stream.try_clone().unwrap())
                        .read_line(&mut line)
                        .unwrap();
                    writeln!(stream, "{reply}").unwrap();
                    let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                    request["method"].as_str().unwrap().to_owned()
                })
                .collect()
        });
        (path, server)
    }

    #[test]
    fn a_compatible_daemon_is_accepted_after_one_small_exchange() {
        let metadata = cua_driver_core::daemon::current_daemon_metadata();
        let reply = serde_json::json!({"ok": true, "result": metadata}).to_string();
        let (path, server) = daemon_answering(vec![reply]);
        assert_eq!(daemon_problem(&path, || "absent".into()), None);
        // Never `list`, which serializes every tool schema.
        assert_eq!(server.join().unwrap(), ["metadata"]);
    }

    #[test]
    fn a_missing_or_silent_daemon_reads_as_not_running() {
        let directory = cua_driver_testkit::socket_tempdir().unwrap();
        let nothing = directory.path().join("nothing.sock");
        assert_eq!(
            daemon_problem(nothing.to_str().unwrap(), || "absent".into()).as_deref(),
            Some("absent")
        );
        let (path, server) = daemon_answering(vec!["not a daemon".into()]);
        assert_eq!(
            daemon_problem(&path, || "absent".into()).as_deref(),
            Some("absent")
        );
        server.join().unwrap();
    }

    #[test]
    fn a_daemon_that_refuses_the_handshake_is_incompatible_not_missing() {
        let reply = r#"{"ok":false,"error":"unknown method","exit_code":64}"#;
        let (path, server) = daemon_answering(vec![reply.into()]);
        assert_eq!(
            daemon_problem(&path, || "absent".into()),
            Some(format!(
                "Cua Driver daemon on {path} is incompatible: daemon transport error on {path}: \
                 daemon metadata request failed: unknown method"
            ))
        );
        server.join().unwrap();
    }
}

/// The command that starts a daemon on `socket_path` when a daemon-only
/// command finds none (#4802).
///
/// `call` never starts one itself. On macOS the daemon must run as the Cua
/// Driver app through LaunchServices, so it uses the app's own Accessibility
/// and Screen Recording grants. A bare `serve` from a shell would run inside
/// the caller's process tree and use the caller's grants instead. An embedded
/// host runs its own daemon in its process tree, so it keeps `serve`.
fn daemon_start_hint(socket_path: &str) -> String {
    let cli_name = crate::bundle::cli_name();
    let default_socket = socket_path == crate::serve::default_socket_path();
    let socket = shell_argument(socket_path);
    #[cfg(target_os = "macos")]
    if !cua_driver_core::embedded_mode() {
        return if default_socket {
            format!("Start it with: {cli_name} permissions grant")
        } else {
            // LaunchServices starts the app in `/`, so a relative path would
            // name a different socket than the one this command used.
            let absolute = std::path::absolute(socket_path)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| socket_path.to_owned());
            let app = shell_argument(&crate::bundle::app_bundle_path());
            // `sockaddr_un.sun_path` holds 104 bytes on macOS, NUL included.
            const MAX_SOCKET_PATH: usize = 103;
            if absolute.len() > MAX_SOCKET_PATH {
                format!(
                    "{} is longer than the {MAX_SOCKET_PATH} bytes macOS allows for a socket path. \
                     Start it with: open -n -g {app} --args serve --socket <shorter absolute path>, \
                     then pass the same --socket here.",
                    shell_argument(&absolute)
                )
            } else {
                format!(
                    "Start it with: open -n -g {app} --args serve --socket {}",
                    shell_argument(&absolute)
                )
            }
        };
    }
    if default_socket {
        format!("Start it with: {cli_name} serve")
    } else {
        format!("Start it with: {cli_name} serve --socket {socket}")
    }
}

/// Quote `value` so a hint stays one argument when pasted into a POSIX
/// shell. Windows pipe names are printed as they are.
fn shell_argument(value: &str) -> String {
    let plain = !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+:,@%=".contains(c));
    if plain || cfg!(target_os = "windows") {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

/// Compatibility with a daemon from before session negotiation.
fn legacy_call(
    socket_path: &str,
    tool: &str,
    args_for_daemon: serde_json::Value,
) -> anyhow::Result<crate::serve::DaemonResponse> {
    let named_session = args_for_daemon
        .get("session")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|session| !session.is_empty() && session != "default");
    // One-shot CLI processes share one daemon-scoped ownership namespace
    // for explicit public labels. The daemon adds its runtime prefix, so
    // this cannot attach to another daemon generation or transport kind.
    // Anonymous calls keep their disposable per-process lease below.
    let transport_session = if named_session {
        "cli-explicit".to_owned()
    } else {
        format!("cli-{}", uuid::Uuid::new_v4())
    };
    let req = crate::serve::DaemonRequest {
        method: "call".into(),
        name: Some(tool.to_owned()),
        args: Some(args_for_daemon),
        // Every one-shot call owns one disposable implicit transport
        // session. The daemon closes all lifecycle state attached to it
        // synchronously after the response is received.
        session_id: Some(transport_session.clone()),
        observation_origin: Some(crate::serve::ToolObservationOrigin::Direct),
        client_kind: Some(cua_driver_core::daemon::DaemonClientKind::Cli),
    };
    let response = crate::serve::send_request(socket_path, &req);
    if !named_session {
        let cleanup = crate::serve::DaemonRequest {
            method: "session_end".into(),
            name: None,
            args: None,
            session_id: Some(transport_session),
            observation_origin: None,
            client_kind: Some(cua_driver_core::daemon::DaemonClientKind::Cli),
        };
        let cleanup_result = crate::serve::send_request(socket_path, &cleanup);
        if let Err(error) = cleanup_result {
            eprintln!("warning: disposable session cleanup failed: {error}");
        }
    }
    response
}

/// Invoke a tool through the required running daemon. Prints result to stdout
/// on success and stderr on failure. Exits non-zero when the daemon is absent,
/// unreachable, or the tool returns an error.
/// When `screenshot_out_file` is provided, image content is written there
/// instead of emitted as base64 on stdout.
///
/// `socket_override` — override the daemon socket path (from --socket flag).
pub fn run_call(
    tool: &str,
    json_args: Option<serde_json::Value>,
    screenshot_out_file: Option<String>,
    text_only: bool,
    socket_override: Option<String>,
) {
    // One-shot public calls remain service-backed so policy, session state,
    // AppStateEngine caches, and platform identity have one enforcement point.
    // The Windows UIAccess helper is daemon-internal: routing an untrusted CLI
    // directly to it would bypass this authorization path.
    //
    // When `socket_override` is Some (i.e. caller passed `--socket <path>`),
    // route directly to that path and skip the platform default. Used by
    // integration tests to drive a tempfile-socketed daemon.
    let socket_path = socket_override.unwrap_or_else(crate::serve::default_socket_path);
    require_daemon(&socket_path, || {
        format!(
            "Cua Driver daemon is not running on {socket_path}. \
             `call` does not start it automatically.\n{}",
            daemon_start_hint(&socket_path)
        )
    });

    {
        let mut args_for_daemon = json_args
            .clone()
            .unwrap_or(serde_json::Value::Object(serde_json::Map::new()));
        cua_driver_core::tool_args::sanitize_reserved_args(&mut args_for_daemon);
        let response = match crate::proxy::stream::cli_call(&socket_path, tool, &args_for_daemon) {
            Ok(None) => legacy_call(&socket_path, tool, args_for_daemon),
            Ok(Some(response)) => Ok(response),
            Err(error) => Err(error),
        };
        match response {
            Ok(resp) => {
                if resp.ok {
                    if let Some(result) = resp.result {
                        let is_error = result
                            .get("isError")
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(false);
                        // Walk the content array once: pick up any Image
                        // payloads (either to write to --screenshot-out-file
                        // or to merge into structuredContent below).
                        let mut image_b64: Option<(String, String)> = None;
                        if let Some(content) = result.get("content").and_then(|v| v.as_array()) {
                            for item in content {
                                if item.get("type").and_then(|v| v.as_str()) == Some("image") {
                                    let b64 = item
                                        .get("data")
                                        .and_then(|v| v.as_str())
                                        .map(str::to_owned);
                                    let mime = item
                                        .get("mimeType")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("image/png")
                                        .to_owned();
                                    if let Some(b64) = b64 {
                                        if let Some(ref path) = screenshot_out_file {
                                            use base64::Engine as _;
                                            match base64::engine::general_purpose::STANDARD
                                                .decode(&b64)
                                            {
                                                Ok(bytes) => {
                                                    if let Err(e) = std::fs::write(path, &bytes) {
                                                        eprintln!("--screenshot-out-file: failed to write {path}: {e}");
                                                    }
                                                }
                                                Err(e) => {
                                                    eprintln!("--screenshot-out-file: base64 decode failed: {e}");
                                                }
                                            }
                                        } else {
                                            // Stash for the structuredContent merge below.
                                            image_b64 = Some((b64, mime));
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(out) = render_call_stdout(&result, image_b64, text_only) {
                            println!("{out}");
                        }
                        if is_error {
                            exit(1);
                        }
                    }
                } else {
                    if let Some(err) = resp.error {
                        eprintln!("{err}");
                    }
                    let exit_code = resp.exit_code.unwrap_or(1);
                    exit(exit_code);
                }
            }
            Err(e) => {
                eprintln!("Cua Driver daemon request on {socket_path} failed: {e}");
                exit(1);
            }
        }
    }
}

/// What `cua-driver call` prints to stdout for one tool result.
///
/// By default a tool's `structuredContent` is printed as JSON (with any image
/// payload merged in) and its text blocks are left out, because for most tools
/// the text only restates the structured data. `text_only` (`--text`) prints the
/// text blocks instead; a result with no text blocks falls back to the default
/// output.
fn render_call_stdout(
    result: &serde_json::Value,
    image: Option<(String, String)>,
    text_only: bool,
) -> Option<String> {
    let text_blocks: Vec<&str> = result
        .get("content")
        .and_then(serde_json::Value::as_array)
        .map(|content| {
            content
                .iter()
                .filter(|item| item.get("type").and_then(serde_json::Value::as_str) == Some("text"))
                .filter_map(|item| item.get("text").and_then(serde_json::Value::as_str))
                .collect()
        })
        .unwrap_or_default();
    if text_only && !text_blocks.is_empty() {
        return Some(text_blocks.join("\n"));
    }
    if let Some(structured) = result.get("structuredContent") {
        // Merge image data into the structured payload so a daemon-routed
        // image response still emits `screenshot_png_b64`.
        // Previously this path dropped the image entirely when no
        // --screenshot-out-file was given.
        let mut obj = structured.clone();
        if let Some((b64, mime)) = image {
            if let serde_json::Value::Object(ref mut map) = obj {
                map.insert("screenshot_png_b64".into(), serde_json::Value::String(b64));
                map.insert(
                    "screenshot_mime_type".into(),
                    serde_json::Value::String(mime),
                );
            }
        }
        return Some(serde_json::to_string_pretty(&obj).unwrap_or_else(|_| obj.to_string()));
    }
    if text_blocks.is_empty() {
        None
    } else {
        Some(text_blocks.join("\n"))
    }
}

/// `cua-driver recording <start|stop|status>` — wrapper around
/// `start_recording` / `stop_recording` / `get_recording_state` tools
/// on the running daemon.
///
/// Requires a running daemon (`cua-driver serve`) because recording
/// state lives in the daemon.
pub fn run_recording_cmd(subcommand: &str, args: &[String], socket: Option<&str>) {
    // `render` is pure file-to-file work that doesn't need the daemon;
    // dispatch it before the daemon-running check so it works without
    // a running `cua-driver serve`.
    if subcommand == "render" {
        run_recording_render(args);
        return;
    }

    let socket_path = socket
        .map(str::to_owned)
        .unwrap_or_else(crate::serve::default_socket_path);

    require_daemon(&socket_path, || {
        format!(
            "Cua Driver daemon is not running.\n{}",
            daemon_start_hint(&socket_path)
        )
    });

    match subcommand {
        "start" => {
            let StartRecordingArgs {
                output_dir,
                record_video,
            } = parse_recording_start_args(args);
            let output_dir = match output_dir {
                Some(d) => {
                    // Expand ~ manually.
                    if d.starts_with('~') {
                        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
                        d.replacen('~', &home, 1)
                    } else {
                        d.clone()
                    }
                }
                None => {
                    eprintln!("Usage: cua-driver recording start <output-dir> [--video]");
                    exit(64);
                }
            };

            // Create the directory if it doesn't exist.
            if let Err(e) = std::fs::create_dir_all(&output_dir) {
                eprintln!("Failed to create output directory {output_dir}: {e}");
                exit(1);
            }

            let req = crate::serve::DaemonRequest {
                method: "call".into(),
                name: Some("start_recording".into()),
                args: Some(start_recording_request_args(&output_dir, record_video)),
                // CLI `recording start` is anonymous — the recording is owned by
                // nobody, so only an unconditional stop (CLI / manual) reaps it.
                session_id: None,
                observation_origin: Some(crate::serve::ToolObservationOrigin::Direct),
                client_kind: Some(cua_driver_core::daemon::DaemonClientKind::Cli),
            };
            match crate::serve::send_request(&socket_path, &req) {
                Ok(resp) if resp.ok => {
                    println!("Recording started → {output_dir}");
                    if let Some(warning) = resp
                        .result
                        .as_ref()
                        .and_then(|result| video_start_warning(result, record_video))
                    {
                        eprintln!("{warning}");
                    }
                    if !record_video {
                        println!(
                            "Video is off; pass --video to also write recording.mp4 for `cua-driver recording render`."
                        );
                    }
                    // Query state to show next_turn.
                    let state_req = crate::serve::DaemonRequest {
                        method: "call".into(),
                        name: Some("get_recording_state".into()),
                        args: Some(serde_json::json!({})),
                        session_id: None,
                        observation_origin: Some(crate::serve::ToolObservationOrigin::Direct),
                        client_kind: Some(cua_driver_core::daemon::DaemonClientKind::Cli),
                    };
                    if let Ok(sr) = crate::serve::send_request(&socket_path, &state_req) {
                        if let Some(result) = sr.result {
                            let sc = result
                                .get("structuredContent")
                                .or_else(|| result.get("structured_content"));
                            if let Some(next_turn) =
                                sc.and_then(|s| s.get("next_turn")).and_then(|v| v.as_u64())
                            {
                                println!("Next turn: {next_turn:05}");
                            }
                        }
                    }
                }
                Ok(resp) => {
                    if let Some(e) = resp.error {
                        eprintln!("{e}");
                    }
                    exit(1);
                }
                Err(e) => {
                    eprintln!("recording start: {e}");
                    exit(1);
                }
            }
        }

        "stop" => {
            let req = crate::serve::DaemonRequest {
                method: "call".into(),
                name: Some("stop_recording".into()),
                args: Some(serde_json::json!({})),
                session_id: None,
                observation_origin: Some(crate::serve::ToolObservationOrigin::Direct),
                client_kind: Some(cua_driver_core::daemon::DaemonClientKind::Cli),
            };
            match crate::serve::send_request(&socket_path, &req) {
                Ok(resp) if resp.ok => println!("Recording stopped."),
                Ok(resp) => {
                    if let Some(e) = resp.error {
                        eprintln!("{e}");
                    }
                    exit(1);
                }
                Err(e) => {
                    eprintln!("recording stop: {e}");
                    exit(1);
                }
            }
        }

        "status" | "" => {
            let req = crate::serve::DaemonRequest {
                method: "call".into(),
                name: Some("get_recording_state".into()),
                args: Some(serde_json::json!({})),
                session_id: None,
                observation_origin: Some(crate::serve::ToolObservationOrigin::Direct),
                client_kind: Some(cua_driver_core::daemon::DaemonClientKind::Cli),
            };
            match crate::serve::send_request(&socket_path, &req) {
                Ok(resp) if resp.ok => {
                    if let Some(result) = resp.result {
                        let sc = result
                            .get("structuredContent")
                            .or_else(|| result.get("structured_content"))
                            .cloned()
                            .unwrap_or(serde_json::json!({}));
                        let enabled = sc.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false);
                        let out_dir = sc
                            .get("output_dir")
                            .and_then(|v| v.as_str())
                            .unwrap_or("(none)");
                        let next_turn = sc.get("next_turn").and_then(|v| v.as_u64()).unwrap_or(0);
                        println!(
                            "Recording: {}",
                            if enabled { "enabled" } else { "disabled" }
                        );
                        if enabled {
                            println!("  output_dir: {out_dir}");
                            println!("  next_turn:  {next_turn:05}");
                        }
                    }
                }
                Ok(resp) => {
                    if let Some(e) = resp.error {
                        eprintln!("{e}");
                    }
                    exit(1);
                }
                Err(e) => {
                    eprintln!("recording status: {e}");
                    exit(1);
                }
            }
        }

        other => {
            eprintln!("Unknown recording subcommand '{other}'. Valid: start <dir> [--video], stop, status, render <input-dir> <out.mp4> [--no-zoom] [--scale N] [--fast-forward]");
            exit(64);
        }
    }
}

/// The words `run_recording_cmd` gets after the `recording` subcommand.
/// `pos` holds the positionals after it; the global parser keeps only
/// positionals, so the flags a subcommand reads are carried through here.
fn recording_subcommand_args<'a>(
    subcommand: &str,
    args: &[String],
    pos: impl Iterator<Item = &'a str>,
) -> Vec<String> {
    if subcommand == "render" {
        return recording_render_args(args);
    }
    let mut rest: Vec<String> = pos.map(str::to_owned).collect();
    if subcommand == "start" && args.iter().any(|arg| arg == "--video") {
        rest.push("--video".to_owned());
    }
    rest
}

/// Parsed `recording start` words.
#[derive(Debug, PartialEq)]
struct StartRecordingArgs<'a> {
    output_dir: Option<&'a String>,
    record_video: bool,
}

fn parse_recording_start_args(args: &[String]) -> StartRecordingArgs<'_> {
    StartRecordingArgs {
        output_dir: args.iter().find(|arg| !arg.starts_with('-')),
        record_video: args.iter().any(|arg| arg == "--video"),
    }
}

/// `start_recording` arguments for `cua-driver recording start`.
/// `recording render` reads the `recording.mp4` that `record_video` writes.
fn start_recording_request_args(output_dir: &str, record_video: bool) -> serde_json::Value {
    serde_json::json!({
        "output_dir": output_dir,
        "record_video": record_video,
    })
}

/// The warning to print when `--video` was asked for but the daemon's
/// `start_recording` result says video capture is not running (for example,
/// ffmpeg is missing). Per-turn recording still runs in that case.
fn video_start_warning(result: &serde_json::Value, record_video: bool) -> Option<String> {
    if !record_video {
        return None;
    }
    let state = result
        .get("structuredContent")
        .or_else(|| result.get("structured_content"))?;
    if state.get("video_active").and_then(|v| v.as_bool()) != Some(false) {
        return None;
    }
    // The daemon's text carries the reason and an install hint after the
    // "Recording started" line.
    let text: String = result
        .get("content")
        .and_then(|c| c.as_array())
        .into_iter()
        .flatten()
        .filter_map(|item| item.get("text").and_then(|t| t.as_str()))
        .collect::<Vec<_>>()
        .join("\n");
    let detail = text
        .split_once('\n')
        .map(|(_, rest)| rest.trim())
        .filter(|rest| !rest.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            let error = state
                .get("last_error")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            format!("Video capture failed (per-turn recording still running): {error}")
        });
    Some(format!(
        "{detail}\nrecording.mp4 will not be written, so `cua-driver recording render` cannot use this recording."
    ))
}

/// The words after `recording render`, flags included. The global parser
/// keeps only positionals, which would drop `--no-zoom`, `--scale N`, and
/// `--fast-forward`; global value options such as `--socket` are left out.
fn recording_render_args(args: &[String]) -> Vec<String> {
    let mut positional_count = 0;
    let mut index = 0;
    while index < args.len() && positional_count < 2 {
        let arg = args[index].as_str();
        if VALUE_FLAGS.contains(&arg) {
            index += 1;
        } else if !arg.starts_with('-') {
            positional_count += 1;
        }
        index += 1;
    }
    let mut out = Vec::new();
    let mut tail = args[index.min(args.len())..].iter();
    while let Some(arg) = tail.next() {
        if VALUE_FLAGS.contains(&arg.as_str()) {
            tail.next();
        } else if !VALUE_FLAGS
            .iter()
            .any(|flag| arg.strip_prefix(flag).is_some_and(|v| v.starts_with('=')))
        {
            out.push(arg.clone());
        }
    }
    out
}

/// Parsed `recording render` words.
#[derive(Debug, PartialEq)]
struct RecordingRenderArgs {
    positionals: Vec<String>,
    no_zoom: bool,
    scale: f64,
    fast_forward: bool,
}

fn parse_recording_render_args(args: &[String]) -> RecordingRenderArgs {
    let mut parsed = RecordingRenderArgs {
        positionals: Vec::new(),
        no_zoom: false,
        scale: 2.0,
        fast_forward: false,
    };
    let mut iter = args.iter();
    while let Some(a) = iter.next() {
        let scale_value = match a.as_str() {
            "--no-zoom" => {
                parsed.no_zoom = true;
                None
            }
            "--fast-forward" => {
                parsed.fast_forward = true;
                None
            }
            "--scale" => iter.next().map(String::as_str),
            other => {
                if let Some(value) = other.strip_prefix("--scale=") {
                    Some(value)
                } else {
                    if !other.starts_with('-') {
                        parsed.positionals.push(other.to_owned());
                    }
                    None
                }
            }
        };
        if let Some(f) = scale_value.and_then(|v| v.parse::<f64>().ok()) {
            parsed.scale = f;
        }
    }
    parsed
}

/// `cua-driver recording render <input-dir> <out.mp4> [--no-zoom] [--scale N] [--fast-forward]`
/// Pure file-to-file work — does NOT go through the daemon.
///
/// The output path is the second positional rather than `--output <out>`.
/// `args` holds the words after `render`, flags included (see
/// [`recording_render_args`]).
fn run_recording_render(args: &[String]) {
    let RecordingRenderArgs {
        positionals,
        no_zoom,
        scale,
        fast_forward,
    } = parse_recording_render_args(args);
    let input_dir = match positionals.first() {
        Some(s) if !s.is_empty() => std::path::PathBuf::from(s),
        _ => {
            eprintln!(
                "Usage: cua-driver recording render <input-dir> <out.mp4> [--no-zoom] [--scale N] [--fast-forward]"
            );
            exit(64);
        }
    };
    let output_path = match positionals.get(1) {
        Some(s) if !s.is_empty() => std::path::PathBuf::from(s),
        _ => {
            eprintln!(
                "Usage: cua-driver recording render <input-dir> <out.mp4> [--no-zoom] [--scale N] [--fast-forward]"
            );
            eprintln!("(second positional argument is the output path)");
            exit(64);
        }
    };

    let opts = cua_driver_core::recording::render::RenderOptions {
        no_zoom,
        default_scale: scale,
        fast_forward,
    };
    println!(
        "Rendering {} -> {}{}{}",
        input_dir.display(),
        output_path.display(),
        if no_zoom { " (no-zoom baseline)" } else { "" },
        if fast_forward { " (fast-forward)" } else { "" }
    );
    match cua_driver_core::recording::render::render(&input_dir, &output_path, &opts) {
        Ok(res) => {
            println!("✅ Wrote {}", res.output_path.display());
            println!("   input_duration_ms: {:.0}", res.input_duration_ms);
            println!("   zoom_region_count: {}", res.zoom_region_count);
            if fast_forward {
                println!(
                    "   fast_forwarded: {} stretches, {:.1} s",
                    res.skipped_count,
                    res.skipped_ms / 1000.0
                );
                if !res.skip_labels_drawn {
                    eprintln!(
                        "warning: this ffmpeg has no drawtext filter, so skipped stretches carry no '+N s' label"
                    );
                }
            }
        }
        Err(e) => {
            eprintln!("Render failed: {e}");
            exit(1);
        }
    }
}

/// `cua-driver update [--apply]` — check for a newer release and optionally apply it.
///
/// Shares the release lookup with the startup banner via
/// [`crate::version_check::fetch_latest_version`] so both code paths agree on
/// the source (the installer's own version pin, then GitHub) and tag filtering. `--apply` delegates to the canonical
/// installer script — see [`crate::updater`] for why we go through the script
/// instead of re-implementing the asset resolution + atomic swap + GC in Rust.
pub fn run_update_cmd(apply: bool, json: bool) {
    if let Some(owner) = crate::updater::update_owner() {
        print_check_update_state(
            crate::version_check::check_update_state_with_owner(false, Some(owner)),
            json,
        );
        return;
    }
    if apply && crate::bundle::is_local_installation() {
        eprintln!(
            "cua-driver-local is managed by scripts/install-local.sh (or install-local.ps1); \
             refusing to run the release installer from the local product."
        );
        exit(2);
    }
    let apply_started_at = std::time::Instant::now();
    let daemon_was_running = apply && crate::updater::daemon_is_running();
    // `--json` short-circuits the text path entirely so scripted callers
    // get a parseable payload regardless of `--apply`. The check itself
    // routes through the same `check_update_state` the `check-update`
    // verb and the MCP tool use, so all three surfaces agree.
    if json {
        let state = crate::version_check::check_update_state(false);
        let val = serde_json::to_value(&state).unwrap_or_else(|_| serde_json::json!({}));
        let pretty = serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string());
        println!("{pretty}");
        // `--apply` still installs when JSON is on — the JSON is just the
        // pre-install snapshot. Returning here when apply is false keeps
        // the existing "check + suggest" behaviour off the JSON path.
        if !apply {
            crate::version_check::capture_update_state(
                &state,
                crate::telemetry::UpdateCheckSource::Cli,
            );
            return;
        }
    }

    let current = env!("CARGO_PKG_VERSION");
    let selected_channel = crate::release_channel::selected().unwrap_or_else(|error| {
        eprintln!("Cannot read release channel: {error}");
        eprintln!(
            "Repair it with `cua-driver channel set stable` or `cua-driver channel set nightly`."
        );
        exit(1);
    });
    let current_channel = crate::release_channel::ReleaseChannel::from_version(current);
    if !json {
        println!("Current version: {current}");
        println!("Checking for updates…");
    }

    let latest = crate::version_check::fetch_latest_version();
    if let Ok(v) = &latest {
        // Keep the cache in step with what the user was just told.
        crate::version_check::record_latest(selected_channel, v);
    }
    match latest {
        Err(e) => {
            crate::telemetry::capture_update_checked(
                crate::telemetry::UpdateCheckSource::Cli,
                crate::telemetry::UpdateCheckOutcome::Unavailable,
                None,
                false,
            );
            if apply {
                crate::telemetry::capture_update_apply_completed(
                    None,
                    crate::telemetry::UpdateApplyOutcome::Failed,
                    crate::telemetry::UpdateFailureClass::CheckFailed,
                    daemon_was_running,
                    apply_started_at.elapsed(),
                );
            }
            // The error names the real cause: a GitHub API rate limit (with its
            // reset time) is not a network failure, and vice versa.
            tracing::debug!(target: "cua_driver::update", "fetch failed: {e:?}");
            if !json {
                println!("Could not check for updates: {e}");
            }
            exit(1);
        }
        Ok(v)
            if !crate::version_check::update_is_available(
                &v,
                current,
                current_channel,
                selected_channel,
            ) =>
        {
            crate::telemetry::capture_update_checked(
                crate::telemetry::UpdateCheckSource::Cli,
                crate::telemetry::UpdateCheckOutcome::UpToDate,
                Some(&v),
                false,
            );
            if apply {
                crate::telemetry::capture_update_apply_completed(
                    Some(&v),
                    crate::telemetry::UpdateApplyOutcome::AlreadyCurrent,
                    crate::telemetry::UpdateFailureClass::None,
                    daemon_was_running,
                    apply_started_at.elapsed(),
                );
            }
            if !json {
                println!("Already up to date.");
            }
        }
        Ok(v) => {
            crate::telemetry::capture_update_checked(
                crate::telemetry::UpdateCheckSource::Cli,
                crate::telemetry::UpdateCheckOutcome::Available,
                Some(&v),
                false,
            );
            if !json {
                println!("New version available: {v}");
            }

            if !apply {
                if !json {
                    println!();
                    println!("Run with --apply to download and install it:");
                    println!("  cua-driver update --apply");
                    println!();
                    println!("Or reinstall directly:");
                    println!("  {}", crate::updater::manual_install_one_liner());
                }
                return;
            }

            if !json {
                println!("Downloading and installing cua-driver {v}…");
            }
            crate::telemetry::capture_update_apply_started(&v, daemon_was_running);
            match crate::updater::run_install_script(&v) {
                Ok(s) if s.success() => {
                    crate::telemetry::capture_update_apply_completed(
                        Some(&v),
                        crate::telemetry::UpdateApplyOutcome::Installed,
                        crate::telemetry::UpdateFailureClass::None,
                        daemon_was_running,
                        apply_started_at.elapsed(),
                    );
                    // What was "latest" before this install says nothing about
                    // what is latest after it.
                    crate::version_check::invalidate_cache();
                    if !json {
                        println!("Installed cua-driver {v}.");
                    }
                    if daemon_was_running {
                        #[cfg(target_os = "macos")]
                        println!("The installer reloads an active Cua Driver LaunchAgent. If you started serve manually, restart it with your original flags and environment.");
                        #[cfg(not(target_os = "macos"))]
                        {
                            println!();
                            println!("A daemon was running before the install. Restart it to pick up the new binary:");
                            println!("  cua-driver stop && cua-driver serve");
                        }
                    }
                }
                Ok(s) => {
                    crate::telemetry::capture_update_apply_completed(
                        Some(&v),
                        crate::telemetry::UpdateApplyOutcome::Failed,
                        crate::telemetry::UpdateFailureClass::InstallerExit,
                        daemon_was_running,
                        apply_started_at.elapsed(),
                    );
                    eprintln!(
                        "Installation failed (exit {}). Re-run install manually:",
                        s.code().unwrap_or(1)
                    );
                    eprintln!("  {}", crate::updater::manual_install_one_liner());
                    exit(s.code().unwrap_or(1));
                }
                Err(e) => {
                    crate::telemetry::capture_update_apply_completed(
                        Some(&v),
                        crate::telemetry::UpdateApplyOutcome::Failed,
                        crate::telemetry::UpdateFailureClass::InstallerLaunch,
                        daemon_was_running,
                        apply_started_at.elapsed(),
                    );
                    eprintln!("Failed to launch installer: {e}");
                    #[cfg(windows)]
                    eprintln!("  (is powershell.exe on PATH?)");
                    #[cfg(not(windows))]
                    eprintln!("  (is bash + curl on PATH?)");
                    exit(1);
                }
            }
        }
    }
}

/// `cua-driver permissions status|grant`.
pub fn run_permissions_cmd(subcommand: &str, json: bool) {
    match subcommand {
        "status" => run_permissions_status(json),
        "grant" => run_permissions_grant(),
        other => {
            eprintln!("unknown permissions subcommand '{other}'. Valid: status, grant, vnc.");
            exit(64);
        }
    }
}

/// Report the Accessibility and Screen Recording status Cua Driver runs
/// with — reliably, or not at all.
///
/// macOS attributes these permissions to the *responsible process*. When
/// the background service is running, we ask it: its answer is the one its
/// tool calls get, and its `source` names whose grants they are (Cua
/// Driver's own, or the app that started it). When it isn't, we start the
/// app briefly in the background (LaunchServices, so it is its own
/// responsible process) to read the status, then it exits. We never fall
/// back to an in-process check: that would report the *calling terminal's*
/// grants and could print "on" while Cua Driver itself has none. If no
/// reliable answer is possible we say so and give exactly one next step.
/// Never raises a prompt.
fn run_permissions_status(json: bool) {
    let socket = crate::serve::default_socket_path();
    let cli_name = crate::bundle::cli_name();

    let is_listening = crate::serve::is_daemon_listening(&socket);
    let daemon_status: Option<serde_json::Value> = if is_listening {
        let req = crate::serve::DaemonRequest {
            method: "call".into(),
            name: Some("check_permissions".into()),
            args: Some(serde_json::json!({ "prompt": false })),
            session_id: None,
            observation_origin: Some(crate::serve::ToolObservationOrigin::Direct),
            client_kind: Some(cua_driver_core::daemon::DaemonClientKind::Cli),
        };
        let result = crate::serve::send_request(&socket, &req)
            .ok()
            .filter(|r| r.ok)
            .and_then(|r| r.result);
        if let Some(content) = result
            .as_ref()
            .filter(|res| !json && res["structuredContent"].get("accessibility").is_none())
            .and_then(|res| res["content"].as_array())
        {
            for text in content.iter().filter_map(|item| item["text"].as_str()) {
                println!("{text}");
            }
            return;
        }
        result
            .as_ref()
            .and_then(|result| daemon_permission_status(result, json))
    } else {
        None
    };
    // Not running (or not able to answer yet): read it from the app itself.
    #[cfg(target_os = "macos")]
    let daemon_status = daemon_status.or_else(read_permissions_via_launchservices);

    let Some(mut structured) = daemon_status else {
        // No reliable answer. Emit NO accessibility/screen_recording booleans —
        // nothing downstream can misread a false "on".
        let (reason, next_step) = permission_status_unavailable(cli_name, is_listening);
        if json {
            let payload = serde_json::json!({
                "daemon_running": is_listening,
                "status": "unknown",
                "reason": reason,
                "next_step": next_step,
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string())
            );
            return;
        }
        println!("{reason}");
        println!("Next: {next_step}");
        return;
    };

    if json {
        if let Some(object) = structured.as_object_mut() {
            object
                .entry("daemon_running")
                .or_insert(serde_json::Value::Bool(is_listening));
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&structured).unwrap_or_else(|_| structured.to_string())
        );
        return;
    }
    print!("{}", permission_status_text(&structured, cli_name));
}

fn daemon_permission_status(result: &serde_json::Value, json: bool) -> Option<serde_json::Value> {
    let status = result.get("structuredContent")?;
    // Only macOS uses the grant formatter. Windows and Linux supply their
    // own human-readable text and report capabilities in structuredContent.
    let native = (status["uia"].is_boolean() && status["post_message"].is_boolean())
        || (status["x11"].is_boolean() && status["wayland"].is_boolean());
    (status.get("accessibility").is_some() || (json && native)).then(|| status.clone())
}

/// Trust the booleans only when they belong to the Cua Driver app itself
/// (`driver-daemon`): otherwise they are the launching app's grants. A
/// missing `source` (non-macOS, no per-app permissions) is trusted as-is.
#[cfg(any(target_os = "macos", test))]
fn answers_for_cua_driver(structured: &serde_json::Value) -> bool {
    structured
        .get("source")
        .and_then(|src| src.get("attribution"))
        .and_then(|v| v.as_str())
        .map(|a| a == "driver-daemon")
        .unwrap_or(true)
}

/// Read the status by starting the installed app briefly in the background.
#[cfg(target_os = "macos")]
fn read_permissions_via_launchservices() -> Option<serde_json::Value> {
    if !std::path::Path::new(&crate::bundle::app_bundle_path()).exists() {
        return None;
    }
    launchservices_permission_host(false, false)
        .ok()
        .filter(answers_for_cua_driver)
}

/// Why no reliable status is available, and the one thing to do next.
fn permission_status_unavailable(cli_name: &str, is_listening: bool) -> (String, String) {
    #[cfg(target_os = "macos")]
    {
        let _ = is_listening;
        let app_path = crate::bundle::app_bundle_path();
        if !std::path::Path::new(&app_path).exists() {
            return (
                format!("Cua Driver isn't installed in Applications ({app_path} is missing)."),
                format!(
                    "install it with `{}`.",
                    crate::updater::manual_install_one_liner()
                ),
            );
        }
        (
            "Couldn't read Cua Driver's permissions: the app didn't answer.".to_owned(),
            format!("run `{cli_name} permissions grant`, which opens a guide and checks again."),
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        if is_listening {
            return (
                "Cua Driver is running but didn't report its permissions.".to_owned(),
                format!("run `{cli_name} doctor` to check the connection."),
            );
        }
        (
            "Couldn't read Cua Driver's permissions: Cua Driver isn't running.".to_owned(),
            format!("start it with `{cli_name} serve`, then run this again."),
        )
    }
}

/// The plain-words status a person reads.
fn permission_status_text(structured: &serde_json::Value, cli_name: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let b = |k: &str| structured.get(k).and_then(|v| v.as_bool()).unwrap_or(false);
    let on_off = |on: bool| if on { "✅ on" } else { "❌ off" };
    let ax = b("accessibility");
    let ax_scope = structured
        .get("accessibility_scope")
        .and_then(|v| v.as_str());
    let sr = b("screen_recording");
    if ax && ax_scope == Some("per_app") {
        let _ = writeln!(
            out,
            "Accessibility (use your mouse and keyboard): ✅ on (selected apps only)"
        );
        let _ = writeln!(
            out,
            "  Unselected apps are denied, and selected apps set to Ask First still need your approval."
        );
    } else {
        let _ = writeln!(
            out,
            "Accessibility (use your mouse and keyboard): {}",
            on_off(ax)
        );
    }
    let _ = writeln!(
        out,
        "Screen Recording (see your screen):          {}",
        on_off(sr)
    );
    match structured
        .get("screen_recording_capturable")
        .and_then(|v| v.as_bool())
    {
        Some(true) => {
            let _ = writeln!(out, "Test screenshot:                             ✅ works");
        }
        Some(false) => {
            let _ = writeln!(
                out,
                "Test screenshot:                             ❌ failed"
            );
            if sr {
                let _ = writeln!(
                    out,
                    "  Screen Recording is on, but a test screenshot still failed."
                );
            }
        }
        None => {
            if let Some(day) = direct_capture_verified_on(structured) {
                let _ = writeln!(
                    out,
                    "Test screenshot:                             ✅ worked on {day} \
                     (checked by `{cli_name} permissions grant`)"
                );
            } else if sr {
                let _ = writeln!(
                    out,
                    "Test screenshot:                             not checked yet"
                );
            }
        }
    }
    let source = structured.get("source");
    let attribution = source
        .and_then(|s| s.get("attribution"))
        .and_then(|v| v.as_str());
    if attribution == Some("host") {
        let _ = writeln!(
            out,
            "These are the permissions of the app Cua Driver runs inside."
        );
        if !(ax && sr) {
            let _ = writeln!(
                out,
                "Next: turn them on for the app Cua Driver runs inside."
            );
        }
        return out;
    }
    if attribution == Some("caller") {
        let starter = source
            .and_then(|s| {
                s.get("responsible_bundle_id")
                    .and_then(|v| v.as_str())
                    .or_else(|| s.get("responsible_executable").and_then(|v| v.as_str()))
            })
            .unwrap_or("the app that started Cua Driver");
        let _ = writeln!(
            out,
            "These are the permissions of {starter}, not the Cua Driver app. \
             Cua Driver uses them for as long as it runs this way."
        );
        if !(ax && sr) {
            let _ = writeln!(
                out,
                "Next: turn them on for {starter}, or run `{cli_name} stop` and then \
                 `{cli_name} permissions grant` to use Cua Driver's own permissions."
            );
        }
        return out;
    }
    let direct_capture_unverified = structured.get("direct_capture_status")
        == Some(&serde_json::json!("not_checked"))
        && direct_capture_verified_on(structured).is_none();
    if !(ax && sr) || direct_capture_unverified {
        let _ = writeln!(out, "Next: run `{cli_name} permissions grant`.");
    }
    out
}

/// The UTC day of the last successful `permissions grant` test screenshot.
/// The platform clears this record whenever a later probe fails.
fn direct_capture_verified_on(structured: &serde_json::Value) -> Option<&str> {
    structured
        .get("direct_capture_verification")?
        .get("verified_at")?
        .as_str()?
        .get(..10)
}

/// Whether an earlier `permissions grant` had already recorded a working
/// test screenshot, read from the status taken before this run's probe. A
/// record means macOS may have answered from its saved consent without asking.
#[cfg(any(target_os = "macos", test))]
fn permission_grant_direct_capture_history(before: &serde_json::Value) -> String {
    match direct_capture_verified_on(before) {
        Some(day) => format!(
            "A test screenshot had already worked on {day}, so macOS may not have asked again."
        ),
        None => {
            "This is the first working test screenshot recorded for this Cua Driver.".to_owned()
        }
    }
}

#[cfg(any(target_os = "macos", test))]
fn permission_flag(structured: &serde_json::Value, key: &str) -> bool {
    structured
        .get(key)
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
}

#[cfg(any(target_os = "macos", test))]
fn permission_grant_is_ready(structured: &serde_json::Value) -> bool {
    permission_flag(structured, "accessibility")
        && permission_flag(structured, "screen_recording")
        && permission_flag(structured, "screen_recording_capturable")
        && structured
            .get("direct_capture_verification_error")
            .is_none()
        && structured
            .get("direct_capture_verification")
            .is_some_and(serde_json::Value::is_object)
}

#[cfg(any(target_os = "macos", test))]
fn permission_grant_needs_direct_capture(structured: &serde_json::Value) -> bool {
    permission_flag(structured, "screen_recording")
        && !permission_flag(structured, "screen_recording_capturable")
}

#[cfg(any(target_os = "macos", test))]
fn permission_status_request() -> crate::serve::DaemonRequest {
    crate::serve::DaemonRequest {
        method: "call".into(),
        name: Some("check_permissions".into()),
        args: Some(serde_json::json!({
            "prompt": false,
            "probe_direct_capture": false,
        })),
        session_id: None,
        observation_origin: Some(crate::serve::ToolObservationOrigin::Direct),
        client_kind: Some(cua_driver_core::daemon::DaemonClientKind::Cli),
    }
}

/// Handle the private LaunchServices child used by `permissions grant`.
///
/// This runs before ordinary CLI wrapping and never opens a daemon socket. The
/// app bundle asks macOS for the grants under its own responsible-process
/// identity, and macOS remains the only surface that can approve them.
#[cfg(target_os = "macos")]
pub fn run_permissions_host_request_if_requested() -> Option<i32> {
    use std::io::Write as _;
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

    let args = std::env::args().skip(1).collect::<Vec<_>>();
    if args.first().map(String::as_str) != Some(platform_macos::tools::PERMISSIONS_HOST_REQUEST_ARG)
    {
        return None;
    }
    if !crate::bundle::is_executable_inside_cuadriver_app() {
        eprintln!("permission host request requires the installed CuaDriver app bundle");
        return Some(77);
    }
    let result_file = args
        .windows(2)
        .find(|pair| pair[0] == "--result-file")
        .map(|pair| pair[1].clone());
    let Some(result_file) = result_file else {
        eprintln!("permission host request omitted --result-file");
        return Some(64);
    };
    let result_path = std::path::Path::new(&result_file);
    let expected_parent = std::fs::canonicalize(std::env::temp_dir()).ok();
    let actual_parent = result_path.parent().and_then(|parent| {
        std::fs::canonicalize(parent)
            .ok()
            .or_else(|| Some(parent.to_path_buf()))
    });
    let valid_name = result_path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("cua-driver-permissions-") && name.ends_with(".json"));
    if !valid_name || expected_parent != actual_parent {
        eprintln!("permission host result path is outside the private temporary-file namespace");
        return Some(64);
    }
    let probe_direct_capture = args.iter().any(|arg| arg == "--probe-direct-capture");
    let prompt = !args.iter().any(|arg| arg == "--status-only");
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("permission host runtime failed: {error}");
            return Some(70);
        }
    };
    let result = runtime.block_on(
        platform_macos::tools::request_permissions_from_launchservices_host(
            prompt,
            probe_direct_capture,
        ),
    );
    let payload = match serde_json::to_vec(&result) {
        Ok(payload) => payload,
        Err(error) => {
            eprintln!("permission host result serialization failed: {error}");
            return Some(70);
        }
    };
    let write_result = std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(result_path)
        .and_then(|mut file| {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            file.write_all(&payload)
        });
    match write_result {
        Ok(()) => Some(0),
        Err(error) => {
            eprintln!("permission host result write failed: {error}");
            Some(74)
        }
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn request_permissions_via_launchservices(
    probe_direct_capture: bool,
) -> Result<serde_json::Value, String> {
    launchservices_permission_host(true, probe_direct_capture)
}

/// Start the installed app through LaunchServices (so it is its own
/// responsible process), let it read — and with `prompt`, request the next
/// missing permission — and return its structured status.
#[cfg(target_os = "macos")]
fn launchservices_permission_host(
    prompt: bool,
    probe_direct_capture: bool,
) -> Result<serde_json::Value, String> {
    use std::fs::OpenOptions;
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
    use std::process::{Command as ProcessCommand, Stdio};
    use std::time::{SystemTime, UNIX_EPOCH};

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| format!("system clock unavailable: {error}"))?
        .as_nanos();
    let result_file = std::env::temp_dir().join(format!(
        "cua-driver-permissions-{}-{nonce}.json",
        std::process::id()
    ));
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&result_file)
        .map_err(|error| format!("create permission result file: {error}"))?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
        .map_err(|error| format!("secure permission result file: {error}"))?;

    let app_name = crate::bundle::app_name();
    let app_path = crate::bundle::app_bundle_path();
    let mut args = vec![
        "-n".to_owned(),
        "-W".to_owned(),
        "-g".to_owned(),
        app_path.to_owned(),
        "--args".to_owned(),
        platform_macos::tools::PERMISSIONS_HOST_REQUEST_ARG.to_owned(),
        "--result-file".to_owned(),
        result_file.to_string_lossy().into_owned(),
    ];
    if probe_direct_capture {
        args.push("--probe-direct-capture".to_owned());
    }
    if !prompt {
        args.push("--status-only".to_owned());
    }
    let mut child = ProcessCommand::new("/usr/bin/open")
        .args(&args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("launch {app_name} permission host: {error}"))?;
    let status = {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(180);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(format!(
                        "{app_name} permission host timed out after 180 seconds"
                    ));
                }
                Err(error) => break Err(format!("wait for {app_name} permission host: {error}")),
            }
        }
    };
    let payload = status.and_then(|status| {
        if !status.success() {
            return Err(format!(
                "{app_name} permission host exited with {:?}",
                status.code()
            ));
        }
        std::fs::read(&result_file).map_err(|error| format!("read permission host result: {error}"))
    });
    let _ = std::fs::remove_file(&result_file);
    let payload = payload?;
    let result: serde_json::Value = serde_json::from_slice(&payload)
        .map_err(|error| format!("parse permission host result: {error}"))?;
    result
        .get("structuredContent")
        .cloned()
        .ok_or_else(|| "permission host returned no structured status".to_owned())
}

/// Launch CuaDriver via LaunchServices so the permission prompt attributes to
/// com.trycua.driver, wait (user-paced) for the daemon to come up — its socket
/// only appears once the permissions gate passes, i.e. the grant was given —
/// then report the driver's own status.
fn run_permissions_grant() {
    #[cfg(target_os = "macos")]
    {
        let cli_name = crate::bundle::cli_name();
        let app_name = crate::bundle::app_name();
        let app_path = crate::bundle::app_bundle_path();
        let bundle_id = crate::bundle::bundle_id();
        let socket = crate::serve::default_socket_path();
        let daemon_already_running = crate::serve::is_daemon_listening(&socket);
        if daemon_already_running {
            println!("Cua Driver is running. Checking its permissions…");
            println!(
                "If a switch is off, macOS shows a prompt and Cua Driver appears in \
                 System Settings. Turn its switch on there."
            );
        } else {
            println!("Opening Cua Driver to set up its permissions.");
            println!(
                "A small window walks you through two switches in System Settings: \
                 Accessibility, then Screen Recording. This command continues by itself."
            );
            if let Err(e) = launch_daemon_and_wait(&socket, 180, &[]) {
                eprintln!("\nCua Driver didn't start: {e}");
                eprintln!(
                    "Turn on Cua Driver under Accessibility and Screen Recording in \
                     System Settings → Privacy & Security, then run `{cli_name} permissions grant` again."
                );
                exit(1);
            }
        }
        // Since #1761 the daemon binds its socket IMMEDIATELY — before the
        // permissions gate completes — so the first `check_permissions`
        // query returns "pending" while the grant is still missing. First poll
        // only the non-prompting TCC preflight booleans. Direct
        // ScreenCaptureKit access has its own Tahoe consent and is requested
        // explicitly below, after we explain the system dialog.
        //
        // The gate uses short-lived probes because `AXIsProcessTrusted` is
        // cached per process. While those probes are pending, the stable daemon
        // rejects tool calls with a retryable response; tolerate that state
        // rather than bailing on the first non-success response.
        let req = permission_status_request();
        // A dedicated LaunchServices child requests the grants under the
        // CuaDriver app identity. No prompt-capable method exists on the
        // agent-reachable daemon socket.
        let staged_status = request_permissions_via_launchservices(false).ok();
        let poll_deadline = std::time::Instant::now() + std::time::Duration::from_secs(180);
        let mut ax = staged_status
            .as_ref()
            .is_some_and(|status| permission_flag(status, "accessibility"));
        let mut sr = staged_status
            .as_ref()
            .is_some_and(|status| permission_flag(status, "screen_recording"));
        // The request above asks for one permission (Accessibility first).
        // Screen Recording is asked for once Accessibility is on, so macOS
        // never has two Cua Driver prompts up at once. A Cua Driver we just
        // started runs its own guide, which asks at that moment; only an
        // already-running one (its guide long finished) needs us to ask.
        let mut asked_screen_recording = ax || !daemon_already_running;
        loop {
            if let Some(structured) = crate::serve::send_request(&socket, &req)
                .ok()
                .filter(|r| r.ok)
                .and_then(|r| r.result)
                .and_then(|res| res.get("structuredContent").cloned())
            {
                ax = permission_flag(&structured, "accessibility");
                sr = permission_flag(&structured, "screen_recording");
                if ax && sr {
                    break;
                }
            }
            if ax && !sr && !asked_screen_recording {
                asked_screen_recording = true;
                println!("Accessibility is on. Next: Screen Recording.");
                let _ = request_permissions_via_launchservices(false);
            }
            // `send_request` returning None / !ok means the daemon is still
            // gated or briefly unavailable — keep polling.
            if std::time::Instant::now() >= poll_deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_secs(2));
        }
        if !(ax && sr) {
            let missing = match (ax, sr) {
                (false, false) => "Accessibility and Screen Recording",
                (false, true) => "Accessibility",
                (true, false) => "Screen Recording",
                (true, true) => unreachable!(),
            };
            println!("\nStill off after 3 minutes: {missing}.");
            println!(
                "Turn on Cua Driver in System Settings \u{2192} Privacy & Security, then \
                 run `{cli_name} permissions grant` again."
            );
            if !sr {
                println!(
                    "If Cua Driver isn't in the Screen & System Audio Recording list, click +, \
                     choose {app_path}, and turn it on."
                );
            }
            println!(
                "Nobody at this Mac? With Screen Sharing on, `{cli_name} permissions vnc` \
                 can approve the prompts from here or another computer."
            );
            exit(1);
        }

        println!("\nAccessibility and Screen Recording are on.");
        println!(
            "Last check: macOS may ask whether Cua Driver can take screenshots without \
             showing a picker each time. Click Allow. Cua Driver records screen video only, \
             never audio, and this gives it no access to your browser data."
        );
        println!("Taking a test screenshot…");

        let direct_status = request_permissions_via_launchservices(true).ok();
        if let Some((status, error)) = direct_status.as_ref().and_then(|status| {
            status
                .get("direct_capture_verification_error")
                .and_then(|error| error.get("message"))
                .and_then(serde_json::Value::as_str)
                .map(|error| (status, error))
        }) {
            if permission_flag(status, "screen_recording_capturable") {
                eprintln!(
                    "\n❌ Direct capture worked, but its verification could not be recorded: {error}"
                );
            } else {
                eprintln!(
                    "\n❌ Direct capture failed, and the previous verification could not be cleared: {error}"
                );
            }
            exit(1);
        }

        if direct_status
            .as_ref()
            .is_some_and(permission_grant_is_ready)
        {
            if let Some(before) = staged_status.as_ref() {
                println!("\n{}", permission_grant_direct_capture_history(before));
            }
            println!("`{cli_name} permissions status` now shows when this check last worked.");
            println!("✅ All set. Cua Driver can now use this Mac.");
            return;
        }

        eprintln!("\n❌ Cua Driver still can't take a screenshot.");
        if direct_status
            .as_ref()
            .is_some_and(permission_grant_needs_direct_capture)
        {
            eprintln!(
                "Screen Recording is on, but the \"screenshots without a picker\" question \
                 was declined or the test screenshot failed."
            );
        }
        eprintln!(
            "In System Settings \u{2192} Privacy & Security \u{2192} Screen & System Audio Recording, \
             turn on {app_name}, then run `{cli_name} permissions grant` again."
        );
        eprintln!("If it's already on, clear macOS's saved answer and try again:");
        eprintln!("  tccutil reset ScreenCapture {bundle_id}");
        eprintln!("  {cli_name} stop");
        eprintln!("  {cli_name} permissions grant");
        exit(1);
    }
    #[cfg(not(target_os = "macos"))]
    {
        eprintln!("`cua-driver permissions grant` is macOS-only.");
        exit(1);
    }
}

/// `cua-driver check-update [--json] [--no-cache]` — pure check, never installs.
///
/// Mirror of the `check_for_update` MCP tool. Both routes call into
/// [`crate::version_check::check_update_state`] so the CLI and MCP
/// surfaces never disagree on which release is "latest".
///
/// Exit codes (mirror `brew outdated` / `npm outdated`):
///   * `0` — a latest version is known (regardless of `update_available`),
///     including a cached one reported together with a lookup `error`
///   * `1` — the check failed (network down, parse error, GitHub 5xx) and no
///     cached version could stand in
///
/// We deliberately do NOT use a non-zero exit to mean "outdated" — that
/// would conflict with every shell script's "non-zero means error"
/// assumption. Hermes parses JSON; humans read text; the signal lives in
/// the payload.
pub fn run_check_update_cmd(json: bool, no_cache: bool) {
    let state = crate::version_check::check_update_state(no_cache);
    print_check_update_state(state, json);
}

fn print_check_update_state(state: crate::version_check::UpdateState, json: bool) {
    crate::version_check::capture_update_state(&state, crate::telemetry::UpdateCheckSource::Cli);

    if json {
        let val = serde_json::to_value(&state).unwrap_or_else(|_| serde_json::json!({}));
        let pretty = serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string());
        println!("{pretty}");
    } else {
        println!("Current: {}", state.current_version);
        match (&state.latest_version, &state.error) {
            (Some(latest), error) => {
                if let Some(err) = error {
                    println!("Latest:  {latest} (cached)");
                    println!();
                    println!("Could not check for updates: {err}");
                } else {
                    println!("Latest:  {latest}");
                }
                if state.update_available {
                    println!();
                    println!("Update available. Run `cua-driver update --apply` to install.");
                    if let Some(url) = &state.release_notes_url {
                        println!("Release notes: {url}");
                    }
                } else if error.is_none() {
                    println!();
                    println!("You're on the latest release.");
                }
            }
            (None, Some(err)) => {
                println!("Latest:  <unavailable>");
                println!();
                println!("Update check unavailable: {err}");
            }
            (None, None) => {
                // Network failed AND no cache existed — `error` should be set;
                // fall through with a generic message in case it isn't.
                println!("Latest:  <unavailable>");
            }
        }
    }

    if state.error.is_some() && state.latest_version.is_none() {
        exit(1);
    }
}

/// `cua-driver kwin-capture status|on|off`.
pub fn run_kwin_capture_cmd(subcommand: &str, override_portal_deny: bool) {
    #[cfg(target_os = "linux")]
    {
        use platform_linux::wayland::kwin_access::{report, save, Setting};
        let setting = match (subcommand, override_portal_deny) {
            ("status", _) => None,
            ("on", false) => Some(Setting::On),
            ("on", true) => Some(Setting::OverridePortalDeny),
            _ => Some(Setting::Off),
        };
        if let Some(setting) = setting {
            if let Err(error) = save(setting) {
                eprintln!("kwin-capture: {error:#}");
                exit(1);
            }
        }
        print!("{}", report());
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (subcommand, override_portal_deny);
        eprintln!("kwin-capture applies to KDE Plasma on Linux only.");
        exit(1);
    }
}

/// Inspect or persist the release channel. Selection never installs by itself;
/// replacement remains explicit through `cua-driver update --apply`.
pub fn run_channel_cmd(subcommand: &str, value: Option<&str>, json: bool) {
    if let Some(owner) = crate::updater::update_owner() {
        if json {
            let current =
                crate::release_channel::ReleaseChannel::from_version(env!("CARGO_PKG_VERSION"));
            println!(
                "{}",
                serde_json::json!({
                    "selected_channel": null,
                    "current_channel": current.map(|channel| channel.as_str()),
                    "current_version": env!("CARGO_PKG_VERSION"),
                    "error": owner.guidance(),
                })
            );
        } else {
            eprintln!("{}", owner.guidance());
        }
        exit(1);
    }
    let result = match subcommand {
        "status" => crate::release_channel::selected(),
        "set" => {
            let channel = value
                .unwrap_or_default()
                .parse::<crate::release_channel::ReleaseChannel>()
                .unwrap_or_else(|error| {
                    eprintln!("{error}");
                    exit(64);
                });
            if let Err(error) = crate::release_channel::set(channel) {
                eprintln!("Failed to save release channel: {error}");
                exit(1);
            }
            Ok(channel)
        }
        _ => unreachable!("validated by parse_command"),
    };

    let selected = result.unwrap_or_else(|error| {
        eprintln!("Failed to read release channel: {error}");
        eprintln!(
            "Repair it with `cua-driver channel set stable` or `cua-driver channel set nightly`."
        );
        exit(1);
    });
    let current = crate::release_channel::ReleaseChannel::from_version(env!("CARGO_PKG_VERSION"));

    if json {
        println!(
            "{}",
            serde_json::json!({
                "selected_channel": selected.as_str(),
                "current_channel": current.map(|channel| channel.as_str()),
                "current_version": env!("CARGO_PKG_VERSION"),
            })
        );
    } else {
        println!("Selected channel: {selected}");
        match current {
            Some(channel) => println!("Current channel:  {channel}"),
            None => println!("Current channel:  development"),
        }
        if subcommand == "set" && current != Some(selected) {
            println!("Run `cua-driver update --apply` to install the latest {selected} release.");
        }
    }
}

/// Every subcommand `--help` names. `cli_docs_json` and the `manifest`
/// catalog must list each one (and only these, plus `dump-docs`); a test
/// keeps the three in step, because the parser is hand-written.
const HELP_SUBCOMMANDS: &[&str] = &[
    "mcp",
    "list-tools",
    "describe",
    "call",
    "serve",
    "stop",
    "revoke",
    "status",
    "config",
    "telemetry",
    "recording",
    "update",
    "check-update",
    "doctor",
    "diagnose",
    "permissions",
    "autostart",
    "skills",
    "manifest",
    "kwin-capture",
    "perception",
    "channel",
    "cursor-theme",
    "cursor",
    "sessions",
    "connect",
    "mcp-config",
    "test",
    "grant",
];

fn cli_docs_json() -> serde_json::Value {
    let mut docs = cli_docs_literal();
    attach_cli_examples(&mut docs);
    for (name, default) in CLI_DEFAULT_SUBCOMMANDS {
        if let Some(cmd) = docs["commands"]
            .as_array_mut()
            .and_then(|cmds| cmds.iter_mut().find(|c| c["name"] == *name))
        {
            cmd["default_subcommand"] = serde_json::json!(default);
        }
    }
    docs
}

/// Help for `cua-driver <command> [<subcommand>...] --help`: the deepest
/// command the positional words name, rendered from `cli_docs_json()`. A word
/// that is not a subcommand (an argument value) ends the walk. `None` when the
/// first word is not a command, so the caller prints the top-level help.
fn command_help(args: &[String]) -> Option<String> {
    let docs = cli_docs_json();
    let mut commands = docs["commands"].as_array()?;
    let mut path = vec!["cua-driver"];
    let mut found = None;
    for word in positional_args(args) {
        let Some(command) = commands.iter().find(|c| c["name"] == word) else {
            break;
        };
        path.push(word);
        found = Some(command);
        let Some(subcommands) = command["subcommands"].as_array() else {
            break;
        };
        commands = subcommands;
    }
    found.map(|command| render_command_help(command, &path.join(" ")))
}

/// One `cli_docs_json()` command as terminal help, in the order of its
/// generated reference page (`scripts/docs-generators/lib/cli-mdx.ts`).
fn render_command_help(command: &serde_json::Value, path: &str) -> String {
    use std::fmt::Write as _;

    let list = |key: &str| command[key].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let text = |value: &serde_json::Value, key: &str| {
        value[key].as_str().unwrap_or_default().trim().to_owned()
    };
    let flag = |value: &serde_json::Value| match value["short_name"].as_str() {
        Some(short) => format!("-{short}, --{}", text(value, "name")),
        None => format!("--{}", text(value, "name")),
    };
    let (arguments, options, flags, subcommands) = (
        list("arguments"),
        list("options"),
        list("flags"),
        list("subcommands"),
    );

    let mut usage = vec![path.to_owned()];
    if !options.is_empty() || !flags.is_empty() {
        usage.push("[OPTIONS]".to_owned());
    }
    for argument in arguments {
        let name = format!("<{}>", text(argument, "name"));
        usage.push(if argument["is_optional"].as_bool().unwrap_or(false) {
            format!("[{name}]")
        } else {
            name
        });
    }
    if !subcommands.is_empty() {
        let required = command["default_subcommand"].is_null();
        usage.push(if required { "<COMMAND>" } else { "[COMMAND]" }.to_owned());
    }

    let mut out = String::new();
    for key in ["abstract", "discussion"] {
        let prose = text(command, key);
        if !prose.is_empty() {
            let _ = writeln!(out, "{prose}\n");
        }
    }
    let _ = writeln!(out, "Usage: {}", usage.join(" "));
    if let Some(default) = command["default_subcommand"].as_str() {
        let _ = writeln!(out, "\nWithout a subcommand, runs {path} {default}.");
    }

    let mut section = |title: &str, rows: Vec<(String, String)>| {
        if rows.is_empty() {
            return;
        }
        let width = rows.iter().map(|(label, _)| label.len()).max().unwrap_or(0);
        let _ = writeln!(out, "\n{title}:");
        for (label, help) in rows {
            let _ = writeln!(out, "  {label:width$}  {help}");
        }
    };
    section(
        "Arguments",
        arguments
            .iter()
            .map(|a| (format!("<{}>", text(a, "name")), text(a, "help")))
            .collect(),
    );
    section(
        "Options",
        options
            .iter()
            .map(|o| {
                let repeat = if o["is_repeatable"].as_bool().unwrap_or(false) {
                    "..."
                } else {
                    ""
                };
                let value = text(o, "type").to_lowercase();
                (format!("{} <{value}>{repeat}", flag(o)), text(o, "help"))
            })
            .chain(flags.iter().map(|f| (flag(f), text(f, "help"))))
            .collect(),
    );
    section(
        "Commands",
        subcommands
            .iter()
            .map(|s| (text(s, "name"), text(s, "abstract")))
            .collect(),
    );

    let examples = list("examples");
    if !examples.is_empty() {
        let _ = writeln!(out, "\nExamples:");
        for example in examples {
            let description = text(example, "description");
            if !description.is_empty() {
                let _ = writeln!(out, "  # {description}");
            }
            let _ = writeln!(out, "  {}", text(example, "command"));
        }
    }
    out
}

/// Command groups that run a default subcommand when given none (the
/// dispatcher's `subcommand.unwrap_or(..)`), for the generated reference.
const CLI_DEFAULT_SUBCOMMANDS: &[(&str, &str)] = &[
    ("sessions", "list"),
    ("permissions", "status"),
    ("recording", "status"),
    ("config", "show"),
    ("skills", "status"),
    ("channel", "status"),
    ("kwin-capture", "status"),
    ("grant", "status"),
];

/// The CLI surface without examples; `attach_cli_examples` adds those.
fn cli_docs_literal() -> serde_json::Value {
    let no_args: Vec<serde_json::Value> = Vec::new();
    let no_options: Vec<serde_json::Value> = Vec::new();
    let no_flags: Vec<serde_json::Value> = Vec::new();
    let no_subcommands: Vec<serde_json::Value> = Vec::new();

    serde_json::json!({
        "name": "cua-driver",
        "version": env!("CARGO_PKG_VERSION"),
        "abstract": "Cross-platform computer-use automation driver.",
        "exit_codes": [
            {"code": 0, "meaning": "Success."},
            {"code": 1, "meaning": "Failure: the daemon is not running or is incompatible, a tool call returned an error, or the operation failed. `call` and direct tool invocations exit with the daemon's result code (1 on a tool error); `update --apply` passes through the installer's status."},
            {"code": 2, "meaning": "Invalid input: tool arguments that are not valid JSON, an unknown `mcp-config` client, or an `update --apply` refused on a local development install."},
            {"code": 64, "meaning": "Usage error: an unknown or missing subcommand or argument, or conflicting flags (for example `revoke` without exactly one of `--session`, `--grant`, or `--all`, or an authorization flag passed to `mcp`)."}
        ],
        "commands": [
            {
                "name": "mcp",
                "abstract": "Run the stdio MCP server.",
                "discussion": "Use apps to select a desktop app and computer to observe and act on it. When policy permits, browser attaches to the selected or front browser and returns tabs and page changes. Pass pid or app on browser to select a process in the same call. Use query to search the page, image for a screenshot, or steps to batch page JavaScript, CDP commands, tab changes and waits. For trajectory recording, use cua-driver recording or the individual tools listed by --legacy-mcp. --pid PID serves only computer, locked to that process. On Windows and Linux, bare cua-driver mcp owns the runtime until stdin closes. On macOS it connects to CuaDriver.app to retain the app identity for desktop permissions. Pass --direct for a process-owned runtime and TCC attribution. --legacy-mcp, --socket, --text-only and embedded hosts serve the full registry.",
                "arguments": no_args,
                "options": [
                    {"name":"socket","short_name":null,"help":"Select an explicit daemon socket or named-pipe endpoint.","type":"String","default_value":null,"is_optional":true},
                    {"name":"host-bundle-id","short_name":null,"help":"Advisory host bundle id label echoed in check_permissions output (embedded mode).","type":"String","default_value":null,"is_optional":true},
                    {"name":"cursor-theme","short_name":null,"help":"Select an installed cursor theme id.","type":"String","default_value":"cua.default","is_optional":true},
                    {"name":"cursor-reduced-motion","short_name":null,"help":"Follow the OS setting, force still frames, or allow animation: auto, on, or off.","type":"String","default_value":"auto","is_optional":true},
                    {"name":"grant","short_name":null,"help":"Pre-authorize a residual standard-mode boundary for a newly launched runtime. Repeatable; supported value: existing-profile.","type":"String","default_value":null,"is_optional":true,"is_repeatable":true},
                    {"name":"image-format","short_name":null,"help":"Default screenshot format for computer and browser (png or jpeg). Overrides image.format for this connection.","type":"String","default_value":null,"is_optional":true},
                    {"name":"image-quality","short_name":null,"help":"Default JPEG quality (1 to 95). Overrides image.quality for this connection.","type":"Number","default_value":null,"is_optional":true},
                    {"name":"pid","short_name":null,"help":"Serve only the live computer tool, locked to this process. Owns its runtime on every platform.","type":"Number","default_value":null,"is_optional":true}
                ],
                "flags": [
                    {"name":"direct","short_name":null,"help":"Own the runtime in this MCP process; mutually exclusive with --socket.","default_value":false},
                    {"name":"embedded","short_name":null,"help":"Declare embedding-host mode. Without --direct, require the host's private service through --socket instead of auto-launching the standalone app.","default_value":false},
                    {"name":"text-only","short_name":null,"help":"Never send image content to this MCP client: request tools without screenshots and replace any remaining image block with a text note.","default_value":false},
                    {"name":"allow-foreground","short_name":null,"help":"Allow apps focus, browser targeting and DevTools setup to bring windows forward. Computer input stays in the background.","default_value":false},
                    {"name":"foreground","short_name":null,"help":"Allow explicit app focus, foreground input and screen crops. Default delivery is background.","default_value":false},
                    {"name":"legacy-mcp","short_name":null,"help":"List the full registry, including the individual browser tools.","default_value":false}
                ],
                "subcommands": no_subcommands
            },
            {
                "name": "list-tools",
                "abstract": "List every registered MCP tool with a one-line description.",
                "discussion": "",
                "arguments": no_args,
                "options": no_options,
                "flags": no_flags,
                "subcommands": no_subcommands
            },
            {
                "name": "describe",
                "abstract": "Print a tool's full description and JSON input schema.",
                "discussion": "",
                "arguments": [{"name":"tool-name","help":"Name of the MCP tool to describe.","type":"String","is_optional":false}],
                "options": no_options,
                "flags": no_flags,
                "subcommands": no_subcommands
            },
            {
                "name": "call",
                "abstract": "Invoke an MCP tool through the running daemon.",
                "discussion": "Requires a Cua Driver daemon. JSON arguments may be passed as a positional JSON object or through stdin.",
                "arguments": [
                    {"name":"tool-name","help":"Name of the MCP tool to invoke.","type":"String","is_optional":false},
                    {"name":"json-args","help":"JSON object for the tool input schema. If omitted, stdin is read when piped.","type":"String","is_optional":true}
                ],
                "options": [
                    {"name":"screenshot-out-file","short_name":null,"help":"Write the first image content block from the response to this path.","type":"Path","default_value":null,"is_optional":true},
                    {"name":"socket","short_name":null,"help":"Override the daemon socket or named-pipe path.","type":"String","default_value":null,"is_optional":true}
                ],
                "flags": [{"name":"text","short_name":null,"help":"Print the result's text content instead of its structured JSON.","default_value":false}],
                "subcommands": no_subcommands
            },
            {
                "name": "serve",
                "abstract": "Run Cua Driver as a long-running daemon.",
                "discussion": "The daemon owns per-process state such as accessibility snapshots, recording state, and cursor overlay state.",
                "arguments": no_args,
                "options": [
                    {"name":"socket","short_name":null,"help":"Override the daemon socket or named-pipe path.","type":"String","default_value":null,"is_optional":true},
                    {"name":"pid-file","short_name":null,"help":"Override the pid-file path.","type":"Path","default_value":null,"is_optional":true},
                    {"name":"permission-mode","short_name":null,"help":"Immutable agent authorization mode: standard, bounded, or unrestricted.","type":"String","default_value":"standard","is_optional":true},
                    {"name":"grant","short_name":null,"help":"Pre-authorize a residual standard-mode boundary. Repeatable; supported value: existing-profile.","type":"String","default_value":null,"is_optional":true,"is_repeatable":true},
                    {"name":"capability-manifest","short_name":null,"help":"Optional narrow-only tool/resource ceiling; required in bounded mode.","type":"Path","default_value":null,"is_optional":true},
                    {"name":"host-bundle-id","short_name":null,"help":"Advisory host bundle id label echoed in check_permissions output (embedded mode).","type":"String","default_value":null,"is_optional":true},
                    {"name":"cursor-theme","short_name":null,"help":"Installed cursor theme id for the agent cursor overlay.","type":"String","default_value":"cua.default","is_optional":true},
                    {"name":"cursor-reduced-motion","short_name":null,"help":"Agent cursor motion: auto follows the OS setting, on forces still frames, off allows animation.","type":"String","default_value":"auto","is_optional":true},
                    {"name":"glide-ms","short_name":null,"help":"Override the agent cursor glide duration, in milliseconds.","type":"Number","default_value":null,"is_optional":true},
                    {"name":"dwell-ms","short_name":null,"help":"Override how long the agent cursor dwells after a click, in milliseconds.","type":"Number","default_value":null,"is_optional":true},
                    {"name":"idle-hide-ms","short_name":null,"help":"Override how long an idle agent cursor stays visible, in milliseconds.","type":"Number","default_value":null,"is_optional":true}
                ],
                "flags": [
                    {"name":"dangerously-bypass-approvals","short_name":null,"help":"Select unrestricted mode and acknowledge its risk.","default_value":false},
                    {"name":"approve-capability-manifest","short_name":null,"help":"Trusted-launcher confirmation that the exact capability manifest was reviewed.","default_value":false},
                    {"name":"no-permissions-gate","short_name":null,"help":"Skip the macOS first-launch permissions gate.","default_value":false},
                    {"name":"no-automation-prompts","short_name":null,"help":"Refuse scripting actions without granted macOS Automation consent.","default_value":false},
                    {"name":"embedded","short_name":null,"help":"Run embedded inside a host app: inherit the host's TCC grants, never prompt or relaunch. Also CUA_DRIVER_EMBEDDED=1.","default_value":false},
                    {"name":"no-overlay","short_name":null,"help":"Disable the agent cursor overlay for this daemon.","default_value":false},
                ],
                "subcommands": no_subcommands
            },
            {
                "name": "stop",
                "abstract": "Ask the running daemon to exit gracefully.",
                "discussion": "",
                "arguments": no_args,
                "options": [
                    {"name":"socket","short_name":null,"help":"Override the daemon socket or named-pipe path.","type":"String","default_value":null,"is_optional":true},
                    {"name":"expected-pid","short_name":null,"help":"Stop only if the daemon's process id is this one (a positive integer).","type":"Number","default_value":null,"is_optional":true}
                ],
                "flags": no_flags,
                "subcommands": no_subcommands
            },
            {
                "name": "grant",
                "abstract": "Manage live, in-memory runtime grants on a running daemon without restarting.",
                "discussion": "Grants are kept only in daemon memory (never written to disk) and apply only in standard permission mode. Granting requires an interactive terminal and daemon-enforced human confirmation (macOS LocalAuthentication or a single-use terminal code). Revocation is deny-only and works without a terminal.",
                "arguments": no_args,
                "options": [
                    {"name":"socket","short_name":null,"help":"Override the daemon socket or named-pipe path.","type":"String","default_value":null,"is_optional":true}
                ],
                "flags": [
                    {"name":"json","short_name":null,"help":"Emit machine-readable JSON output.","default_value":false}
                ],
                "subcommands": [
                    {
                        "name": "existing-profile",
                        "abstract": "Grant attachment to existing logged-in Chromium browser profiles without restarting the daemon.",
                        "discussion": "Requires an interactive terminal (stdin and stderr must be a TTY) and daemon-enforced confirmation. Optional capability manifests still narrow what an agent can access.",
                        "arguments": [],
                        "options": [
                            {"name":"browser","short_name":null,"help":"Chromium browser to grant (chrome, chromium, edge, brave, arc, helium, vivaldi, opera, dia, or all). Repeat for several.","type":"String","default_value":null,"is_optional":true,"is_repeatable":true},
                            {"name":"ttl","short_name":null,"help":"Optional expiry duration between 1s and 24h (for example 30m or 2h). Omit to keep until daemon exit or revoke.","type":"String","default_value":null,"is_optional":true},
                            {"name":"socket","short_name":null,"help":"Override the daemon socket or named-pipe path.","type":"String","default_value":null,"is_optional":true}
                        ],
                        "flags": [
                            {"name":"json","short_name":null,"help":"Emit machine-readable JSON output.","default_value":false}
                        ],
                        "subcommands": []
                    },
                    {
                        "name": "status",
                        "abstract": "Show active startup and live grants on the running daemon. The default subcommand.",
                        "discussion": "",
                        "arguments": [],
                        "options": [
                            {"name":"socket","short_name":null,"help":"Override the daemon socket or named-pipe path.","type":"String","default_value":null,"is_optional":true}
                        ],
                        "flags": [
                            {"name":"json","short_name":null,"help":"Emit machine-readable JSON output.","default_value":false}
                        ],
                        "subcommands": []
                    },
                    {
                        "name": "revoke",
                        "abstract": "Immediately revoke an active grant (and close grant-backed browser connections).",
                        "discussion": "Deny-only, unprompted, and works without a terminal. To revoke one browser when an 'all' grant is active, revoke the whole grant first and re-grant specific browsers.",
                        "arguments": [
                            {"name":"grant","help":"Grant name to revoke (for example existing-profile).","type":"String","is_optional":false}
                        ],
                        "options": [
                            {"name":"browser","short_name":null,"help":"Revoke only this Chromium browser from a scoped grant. Repeat for several.","type":"String","default_value":null,"is_optional":true,"is_repeatable":true},
                            {"name":"socket","short_name":null,"help":"Override the daemon socket or named-pipe path.","type":"String","default_value":null,"is_optional":true}
                        ],
                        "flags": [
                            {"name":"json","short_name":null,"help":"Emit machine-readable JSON output.","default_value":false}
                        ],
                        "subcommands": []
                    }
                ]
            },
            {
                "name": "revoke",
                "abstract": "Revoke one session, one active grant, or every live authorization scope.",
                "discussion": "Revocation is deny-only, works without a terminal, and never accepts an approval token. Pass exactly one of --session, --grant, or --all.",
                "arguments": no_args,
                "options": [
                    {"name":"session","short_name":null,"help":"Exact session id to stop and revoke.","type":"String","default_value":null,"is_optional":true},
                    {"name":"grant","short_name":null,"help":"Active grant name to revoke (for example existing-profile).","type":"String","default_value":null,"is_optional":true},
                    {"name":"browser","short_name":null,"help":"With --grant, revoke only this Chromium browser from a scoped grant. Repeat for several.","type":"String","default_value":null,"is_optional":true,"is_repeatable":true},
                    {"name":"socket","short_name":null,"help":"Override the daemon socket or named-pipe path.","type":"String","default_value":null,"is_optional":true}
                ],
                "flags": [
                    {"name":"all","short_name":null,"help":"Stop and revoke every live session and active grant.","default_value":false},
                    {"name":"json","short_name":null,"help":"Emit machine-readable JSON output.","default_value":false}
                ],
                "subcommands": no_subcommands
            },
            {
                "name": "status",
                "abstract": "Report whether a Cua Driver daemon is running.",
                "discussion": "",
                "arguments": no_args,
                "options": [
                    {"name":"socket","short_name":null,"help":"Override the daemon socket or named-pipe path.","type":"String","default_value":null,"is_optional":true},
                    {"name":"pid-file","short_name":null,"help":"Override the pid-file path.","type":"Path","default_value":null,"is_optional":true}
                ],
                "flags": no_flags,
                "subcommands": no_subcommands
            },
            {
                "name": "sessions",
                "abstract": "List content-free lifecycle summaries for sessions owned by the daemon runtime.",
                "discussion": "",
                "arguments": no_args,
                "options": [{"name":"socket","short_name":null,"help":"Override the daemon socket or named-pipe path.","type":"String","default_value":null,"is_optional":true}],
                "flags": [{"name": "json", "short_name": null, "help": "Emit the machine-readable session summary.", "default_value": false}],
                "subcommands": [
                    {"name": "list", "abstract": "List live sessions. The default subcommand.", "discussion": "", "arguments": [], "options": [], "flags": [], "subcommands": []}
                ]
            },
            {
                "name": "permissions",
                "abstract": "Inspect or raise macOS TCC permission grants (macOS only).",
                "discussion": "macOS only: Accessibility and Screen Recording are macOS TCC grants. See the macOS permissions reference.",
                "arguments": no_args,
                "options": [],
                "flags": [],
                "subcommands": [
                    {"name": "status", "abstract": "Show whether Cua Driver can use your mouse and keyboard (Accessibility) and see your screen (Screen Recording), read-only and without prompts. The default subcommand.", "discussion": "", "arguments": [], "options": [], "flags": [{"name":"json","short_name":null,"help":"Emit machine-readable output.","default_value":false}], "subcommands": []},
                    {"name": "grant", "abstract": "Walk through the Accessibility and Screen Recording switches one at a time, then confirm with a test screenshot.", "discussion": "", "arguments": [], "options": [], "flags": [], "subcommands": []},
                    {"name": "vnc", "abstract": "Approve the permission prompts through the Mac's Screen Sharing (VNC) server, for a Mac nobody is sitting at.", "discussion": "Screen Sharing input does not depend on Cua Driver's own permissions, so this works before they are granted, from this Mac or another computer. Run `permissions grant` on the Mac to raise the prompts, approve each one from screenshots, then check with `permissions status`; once both are on, Cua Driver works natively. Credentials come only from the environment: CUA_VNC_USER and CUA_VNC_PASSWORD for a macOS account (Apple Remote Desktop authentication), or CUA_VNC_PASSWORD alone for a VNC password. Clicks and typing are logged to $CUA_VNC_LOG, default ~/.cache/cua-driver/vnc-approvals.log. Only with the owner's authorization; see the macOS permissions reference.", "arguments": [], "options": [], "flags": [], "subcommands": [
                        {"name": "shot", "abstract": "Save a PNG of the whole screen, readable only by you.", "discussion": "", "arguments": [{"name": "out", "help": "PNG path to write.", "type": "Path", "is_optional": false}], "options": [{"name":"server","short_name":null,"help":"The Mac's Screen Sharing server, host[:port]. Default $CUA_VNC_SERVER, port 5900.","type":"String","default_value":null,"is_optional":true}], "flags": [], "subcommands": []},
                        {"name": "click", "abstract": "Click at a pixel of the screenshot and log what the click approves.", "discussion": "", "arguments": [{"name": "x", "help": "Pixel column in the screenshot.", "type": "Number", "is_optional": false}, {"name": "y", "help": "Pixel row in the screenshot.", "type": "Number", "is_optional": false}], "options": [{"name":"server","short_name":null,"help":"The Mac's Screen Sharing server, host[:port]. Default $CUA_VNC_SERVER, port 5900.","type":"String","default_value":null,"is_optional":true}, {"name":"label","short_name":null,"help":"What the click approves, such as 'CuaDriver: Accessibility'. Required.","type":"String","default_value":null,"is_optional":false}], "flags": [], "subcommands": []},
                        {"name": "type-env", "abstract": "Type the value of an environment variable, then press Return. The value is never printed or logged.", "discussion": "", "arguments": [{"name": "name", "help": "Environment variable that holds the text.", "type": "String", "is_optional": false}], "options": [{"name":"server","short_name":null,"help":"The Mac's Screen Sharing server, host[:port]. Default $CUA_VNC_SERVER, port 5900.","type":"String","default_value":null,"is_optional":true}], "flags": [], "subcommands": []}
                    ]}
                ]
            },
            {
                "name": "connect",
                "abstract": "Connect Claude Code, Codex, Cursor and Factory Droid to Cua Driver: add it to each agent that is installed and install the skill pack.",
                "discussion": "Registers one server named cua-driver with each agent found (through the agent's own CLI, or by merging into Cursor's or Droid's mcp.json without touching other entries) and installs the skill pack. For Droid it also rates each action tool medium in ~/.factory/settings.json, so `droid exec --auto medium` runs them. An agent already connected, including under the older Claude Code name cua-computer-use, is left alone, so it is safe to run again. An agent whose cua-driver server launches a different Cua Driver, such as the one inside Cua Spaces, is reported as using another Cua Driver and left as is; --replace switches Claude Code, Codex and Cursor to this one the way Set up in Cua Spaces does, backing up the config file first. One agent failing does not stop the others; the exit code is non-zero only when an agent was found and none could be connected.",
                "arguments": no_args,
                "options": [{"name":"client","short_name":null,"help":"Connect only this agent (claude, codex, cursor or droid). Repeat for several.","type":"String","default_value":null,"is_optional":true}],
                "flags": [{"name":"dry-run","short_name":null,"help":"Show what would be connected without changing anything.","default_value":false},{"name":"replace","short_name":null,"help":"Switch an agent that uses another Cua Driver, such as the one inside Cua Spaces, to this one.","default_value":false},{"name":"json","short_name":null,"help":"Emit machine-readable output.","default_value":false}],
                "subcommands": no_subcommands
            },
            {
                "name": "mcp-config",
                "abstract": "Print client-specific connection guidance (MCP config where supported) and install the skill pack for that agent.",
                "discussion": "Supported clients include claude, codex, cursor, antigravity, openclaw, opencode, hermes, pi, prime-agent, qwen, droid, zcode, and deepseek-harness. With --client, the cua-driver skill pack is also installed for that agent (not for qwen, droid or zcode, which have no skills folder), and one line on stderr says where; --no-skills skips it.",
                "arguments": no_args,
                "options": [{"name":"client","short_name":null,"help":"Client name to print configuration for.","type":"String","default_value":null,"is_optional":true}],
                "flags": [{"name":"no-skills","short_name":null,"help":"With --client, do not install the cua-driver skill pack for that agent.","default_value":false}],
                "subcommands": no_subcommands
            },
            {
                "name": "recording",
                "abstract": "Control trajectory recording on a running daemon.",
                "discussion": "Recording state lives in the required daemon and survives client reconnects.",
                "arguments": no_args,
                "options": [{"name":"socket","short_name":null,"help":"Override the daemon socket or named-pipe path.","type":"String","default_value":null,"is_optional":true}],
                "flags": no_flags,
                "subcommands": [
                    {
                        "name":"start",
                        "abstract":"Start trajectory recording to a directory.",
                        "discussion":"",
                        "arguments":[{"name":"output-dir","help":"Directory to write turn folders into.","type":"Path","is_optional":false}],
                        "options":[],
                        "flags":[{"name":"video","short_name":null,"help":"Also record the screen to recording.mp4, which `recording render` reads.","default_value":false}],
                        "subcommands":[]
                    },
                    {
                        "name":"stop",
                        "abstract":"Stop trajectory recording.",
                        "discussion":"",
                        "arguments":[],
                        "options":[],
                        "flags":[],
                        "subcommands":[]
                    },
                    {
                        "name":"status",
                        "abstract":"Print the current recording state.",
                        "discussion":"",
                        "arguments":[],
                        "options":[],
                        "flags":[],
                        "subcommands":[]
                    },
                    {
                        "name":"render",
                        "abstract":"Render a recorded trajectory directory to an MP4.",
                        "discussion":"This pure file-to-file path does not require a running daemon.",
                        "arguments":[
                            {"name":"input-dir","help":"Trajectory directory containing recorded turn folders.","type":"Path","is_optional":false},
                            {"name":"out-mp4","help":"Output MP4 path.","type":"Path","is_optional":false}
                        ],
                        "options":[{"name":"scale","short_name":null,"help":"Scale factor for rendered frames.","type":"Number","default_value":null,"is_optional":true}],
                        "flags":[
                            {"name":"no-zoom","short_name":null,"help":"Disable cursor/action zoom effects in the rendered video.","default_value":false},
                            {"name":"fast-forward","short_name":null,"help":"Play each recorded action and the 1.5 s after it at real speed, and squeeze each idle stretch between actions into 0.6 s labelled with its real length.","default_value":false}
                        ],
                        "subcommands":[]
                    }
                ]
            },
            {
                "name": "config",
                "abstract": "Read or mutate persistent driver configuration.",
                "discussion": "Without a subcommand, prints the full config.",
                "arguments": no_args,
                "options": [{"name":"socket","short_name":null,"help":"Override the daemon socket or named-pipe path.","type":"String","default_value":null,"is_optional":true}],
                "flags": no_flags,
                "subcommands": [
                    {"name":"show","abstract":"Print the full config.","discussion":"","arguments":[],"options":[],"flags":[],"subcommands":[]},
                    {"name":"get","abstract":"Print one config key.","discussion":"","arguments":[{"name":"key","help":"Config key to read.","type":"String","is_optional":false}],"options":[],"flags":[],"subcommands":[]},
                    {"name":"set","abstract":"Set one config key.","discussion":"New packed MCP sessions use image.format (png or jpeg) and image.quality (1 to 95) for screenshots. Use default to restore png or JPEG quality 85. Session flags override saved settings and explicit tool arguments take precedence. Cursor motion defaults are saved keys that apply to sessions started afterwards: cursor.motion.style (signature_arc, spring_settle, magnetic, comet_swoop, adaptive, classic), cursor.motion.timing (native, fitts, fixed) and cursor.motion.effects.<trail|glow|magnet|ripple|squish> (on, off, default). Use default for a key to clear it, or cursor.motion default to clear all. A start_session cursor_motion or a set_agent_cursor call overrides the saved default. cursor.badges (minimal, verbose, off) sets the agent cursor badge for every cursor at once; minimal is the default. cursor.float (float at rest and while moving) and cursor.halo (soft glow) are on, off or default and on by default; cursor.rotate is heading (default), lean, off or default. All apply to every cursor at once. get_window_state.max_elements and get_window_state.max_depth save the node budget and depth cap for get_window_state reads that omit them and pass no query or full_output; each is bounded by the platform walk cap (max_elements 2000 on macOS, 5000 on Windows and Linux; max_depth 25 on macOS and Windows, uncapped on Linux), and 0 or default clears it. get_window_state.timeout_ms saves the tree walk budget (100 to 120000 ms) for every read that omits timeout_ms, including run_steps observe. Use 0 or default to restore 1000 ms (2000 on the first Linux read, 4000 for Chromium/Electron). A value passed on the call always wins.","arguments":[{"name":"key","help":"Config key to write.","type":"String","is_optional":false},{"name":"value","help":"Value to store.","type":"String","is_optional":false}],"options":[],"flags":[],"subcommands":[]},
                    {"name":"reset","abstract":"Reset config to defaults.","discussion":"","arguments":[],"options":[],"flags":[],"subcommands":[]}
                ]
            },
            {
                "name": "telemetry",
                "abstract": "Inspect or change content-free product telemetry.",
                "discussion": "Telemetry is default-on. Disable retains the pseudonymous installation ID; reset-id erases the ID and event markers while preserving the preference.",
                "arguments": no_args,
                "options": no_options,
                "flags": no_flags,
                "subcommands": [
                    {"name":"enable","abstract":"Persistently enable telemetry.","discussion":"","arguments":[],"options":[],"flags":[],"subcommands":[]},
                    {"name":"disable","abstract":"Persistently disable every telemetry request.","discussion":"Retains the local installation ID.","arguments":[],"options":[],"flags":[],"subcommands":[]},
                    {"name":"status","abstract":"Show the effective setting and redacted identity state.","discussion":"","arguments":[],"options":[],"flags":[{"name":"json","short_name":null,"help":"Emit JSON.","default_value":false}],"subcommands":[]},
                    {"name":"reset-id","abstract":"Erase the installation ID and event markers.","discussion":"The persisted enabled/disabled preference is retained.","arguments":[],"options":[],"flags":[],"subcommands":[]},
                    {"name":"inspect","abstract":"Build a fixed event payload without sending it.","discussion":"The distinct ID is replaced with a redacted placeholder.","arguments":[{"name":"event","help":"Fixed telemetry event name.","type":"String","is_optional":false}],"options":[],"flags":[{"name":"json","short_name":null,"help":"Emit JSON (the only output format; pass it for forward compatibility).","default_value":false}],"subcommands":[]}
                ]
            },
            {
                "name": "check-update",
                "abstract": "Check whether a newer cua-driver release is available.",
                "discussion": "Read-only. Uses the same update-state payload as the check_for_update MCP tool.",
                "arguments": no_args,
                "options": no_options,
                "flags": [
                    {"name":"json","short_name":null,"help":"Emit a machine-readable JSON payload.","default_value":false},
                    {"name":"no-cache","short_name":null,"help":"Skip the 1-hour on-disk cache and look up the latest release again.","default_value":false}
                ],
                "subcommands": no_subcommands
            },
            {
                "name": "update",
                "abstract": "Check for an update and optionally apply it.",
                "discussion": "The apply path delegates to the canonical platform installer scripts.",
                "arguments": no_args,
                "options": no_options,
                "flags": [
                    {"name":"apply","short_name":null,"help":"Download and install the latest release when one is available.","default_value":false},
                    {"name":"json","short_name":null,"help":"Emit the structured update-state payload.","default_value":false}
                ],
                "subcommands": no_subcommands
            },
            {
                "name": "channel",
                "abstract": "Inspect or change the stable/nightly update channel.",
                "discussion": "Selection is persistent but never installs by itself; use cua-driver update --apply after changing it.",
                "arguments": no_args,
                "options": no_options,
                "flags": no_flags,
                "subcommands": [
                    {"name":"status","abstract":"Show selected and current release channels.","discussion":"","arguments":[],"options":[],"flags":[{"name":"json","short_name":null,"help":"Emit machine-readable channel state.","default_value":false}],"subcommands":[]},
                    {"name":"set","abstract":"Save stable or nightly as the update channel.","discussion":"","arguments":[{"name":"channel","help":"Release channel: stable or nightly.","type":"String","is_optional":false}],"options":[],"flags":[{"name":"json","short_name":null,"help":"Emit machine-readable channel state.","default_value":false}],"subcommands":[]}
                ]
            },
            {
                "name": "doctor",
                "abstract": "Run platform-aware diagnostic probes.",
                "discussion": "Exit code is non-zero when any probe is an error. On macOS it warns about other copies of CuaDriver.app that macOS can launch instead of the installed one, and about permission rows tied to a different path or version.",
                "arguments": no_args,
                "options": no_options,
                "flags": [{"name":"json","short_name":null,"help":"Emit the probe report as JSON.","default_value":false},{"name":"fix","short_name":null,"help":"macOS: make LaunchServices forget every other copy of CuaDriver.app. No files are deleted.","default_value":false}],
                "subcommands": no_subcommands
            },
            {
                "name": "test",
                "abstract": "Alias of `cua-driver doctor`.",
                "discussion": "Runs the same probes with the same exit code. The installers call it as their last step.",
                "arguments": no_args,
                "options": no_options,
                "flags": [{"name":"json","short_name":null,"help":"Emit the probe report as JSON.","default_value":false}],
                "subcommands": no_subcommands
            },
            {
                "name": "diagnose",
                "abstract": "Alias of `cua-driver doctor`.",
                "discussion": "Prints the same probe report. On macOS, `cua-driver permissions status` reports Accessibility and Screen Recording access.",
                "arguments": no_args,
                "options": no_options,
                "flags": [{"name":"json","short_name":null,"help":"Emit the probe report as JSON.","default_value":false}],
                "subcommands": no_subcommands
            },
            {
                "name": "autostart",
                "abstract": "Manage platform-native daemon autostart.",
                "discussion": "Windows registers a logon Scheduled Task. macOS and Linux currently print manual-recipe guidance.",
                "arguments": no_args,
                "options": no_options,
                "flags": no_flags,
                "subcommands": [
                    {"name":"enable","abstract":"Register the autostart entry.","discussion":"","arguments":[],"options":[],"flags":[],"subcommands":[]},
                    {"name":"disable","abstract":"Remove the autostart entry.","discussion":"","arguments":[],"options":[],"flags":[],"subcommands":[]},
                    {"name":"status","abstract":"Print whether autostart is registered and running.","discussion":"`not-registered` is emitted only when Task Scheduler explicitly reports that the named task does not exist. If the task cannot be inspected, the command exits non-zero and reports `permission-denied` or `unknown` together with the original diagnostic.","arguments":[],"options":[],"flags":[],"subcommands":[]},
                    {"name":"kick","abstract":"Start the autostart entry now without re-logging.","discussion":"","arguments":[],"options":[],"flags":[],"subcommands":[]}
                ]
            },
            {
                "name": "kwin-capture",
                "abstract": "Turn exact KWin window capture and activation on or off (Linux).",
                "discussion": "Off by default on every KWin release. The setting is read on every call, so no restart is needed; on waits up to about five seconds for KWin to grant it on KWin 6.7 and older, then prints the status line either way. Only this command changes it; set_config cannot.",
                "arguments": no_args,
                "options": no_options,
                "flags": no_flags,
                "subcommands": [
                    {"name":"status","abstract":"Show the setting, the desktop entry and the Cua KWin helper. The default subcommand.","discussion":"","arguments":[],"options":[],"flags":[],"subcommands":[]},
                    {"name":"on","abstract":"Turn it on; on KWin 6.7 and older also write the desktop entry KWin checks.","discussion":"A screenshot Deny saved in the desktop portal keeps it off unless --override-portal-deny is given. Also loads the Cua KWin helper, when it is installed, and has KWin start it with every session.","arguments":[],"options":[],"flags":[{"name":"override-portal-deny","short_name":null,"help":"Ignore a screenshot Deny saved in the desktop portal.","default_value":false}],"subcommands":[]},
                    {"name":"off","abstract":"Turn it off, remove the desktop entry and unload the Cua KWin helper.","discussion":"","arguments":[],"options":[],"flags":[],"subcommands":[]}
                ]
            },
            {
                "name": "skills",
                "abstract": "Install, update, inspect, or remove the optional agent skill pack.",
                "discussion": "The install script never touches agent skill directories automatically.",
                "arguments": no_args,
                "options": no_options,
                "flags": no_flags,
                "subcommands": [
                    {"name":"install","abstract":"Fetch the versioned skill pack and link detected agents.","discussion":"","arguments":[],"options":[{"name":"from","short_name":null,"help":"Fetch from the main branch instead of the tagged release. Only `main` is accepted; write it as `--from=main`.","type":"String","default_value":null,"is_optional":true}],"flags":[{"name":"all-platforms","short_name":null,"help":"Keep platform-specific skill files for every platform.","default_value":false},{"name":"force","short_name":null,"help":"Re-fetch the skill pack even when the local copy is current.","default_value":false}],"subcommands":[]},
                    {"name":"update","abstract":"Refresh the local skill pack and links.","discussion":"Always re-fetches; takes the same options as install.","arguments":[],"options":[{"name":"from","short_name":null,"help":"Fetch from the main branch instead of the tagged release. Only `main` is accepted; write it as `--from=main`.","type":"String","default_value":null,"is_optional":true}],"flags":[{"name":"all-platforms","short_name":null,"help":"Keep platform-specific skill files for every platform.","default_value":false}],"subcommands":[]},
                    {"name":"uninstall","abstract":"Remove agent skill links.","discussion":"","arguments":[],"options":[],"flags":[{"name":"all","short_name":null,"help":"Also delete the local skill-pack copy.","default_value":false}],"subcommands":[]},
                    {"name":"status","abstract":"Report local skill-pack and per-agent link state.","discussion":"","arguments":[],"options":[],"flags":[],"subcommands":[]},
                    {"name":"path","abstract":"Print the local skill-pack path.","discussion":"","arguments":[],"options":[],"flags":[],"subcommands":[]}
                ]
            },
            {
                "name": "perception",
                "abstract": "Manage the optional cua-perception worker and parse a local PNG with it.",
                "discussion": "parse_visual_regions and perception parse need the worker. The Driver never downloads it by itself.",
                "arguments": no_args,
                "options": no_options,
                "flags": no_flags,
                "subcommands": [
                    {"name":"install","abstract":"Download, verify and install the worker bundle.","discussion":"Verifies the publisher signature over the release catalog and the archive's exact size and SHA-256 before unpacking, then swaps the bundle into place. A running Driver uses it from the next parse. The bundle includes AGPL-3.0-only model files; its licenses are in the notices directory.","arguments":[{"name":"version","help":"cua-perception release to install. Default: the release this Driver was built for.","type":"String","is_optional":true}],"options":[{"name":"local","short_name":null,"help":"Bundle archive or directory you built, installed without a signature check.","type":"Path","default_value":null,"is_optional":true}],"flags":[],"subcommands":[]},
                    {"name":"status","abstract":"Show the installed version, source and path.","discussion":"","arguments":[],"options":[],"flags":[{"name":"json","short_name":null,"help":"Emit machine-readable output.","default_value":false}],"subcommands":[]},
                    {"name":"remove","abstract":"Delete the installed bundle.","discussion":"","arguments":[],"options":[],"flags":[],"subcommands":[]},
                    {"name":"parse","abstract":"Parse one local PNG into canonical visual regions.","discussion":"Requires --json. The capture file supplies source metadata only. The image does not become a Driver capture, and the result is marked ineligible for Driver action authority.","arguments":[],"options":[{"name":"image","short_name":null,"help":"Local PNG path.","type":"Path","default_value":null,"is_optional":false},{"name":"capture","short_name":null,"help":"Local capture source metadata JSON path.","type":"Path","default_value":null,"is_optional":false}],"flags":[{"name":"json","short_name":null,"help":"Emit canonical visual-regions JSON with local-input provenance.","default_value":false}],"subcommands":[]}
                ]
            },
            {
                "name": "manifest",
                "abstract": "Emit a stable JSON description of the CLI surface.",
                "discussion": "Consumers can use this instead of hardcoding launch arguments such as the MCP invocation.",
                "arguments": no_args,
                "options": no_options,
                "flags": [{"name":"pretty","short_name":"p","help":"Pretty-print JSON.","default_value":false}],
                "subcommands": no_subcommands
            },
            {
                "name": "cursor-theme",
                "abstract": "Validate, compile, inspect, preview, install, or remove a local cursor theme.",
                "discussion": "This is a trusted local authoring workflow. Agent-facing tools may select an installed theme id, but cannot install source or compiled theme data.",
                "arguments": no_args,
                "options": no_options,
                "flags": no_flags,
                "subcommands": [
                    {"name":"validate","abstract":"Validate a bounded dotLottie source archive.","discussion":"","arguments":[{"name":"source","help":"Path to the source .lottie archive.","type":"Path","is_optional":false}],"options":[],"flags":[{"name":"development","short_name":null,"help":"Allow the reserved com.example development namespace.","default_value":false}],"subcommands":[]},
                    {"name":"build","abstract":"Compile a validated dotLottie archive into a bounded .cua-theme artifact.","discussion":"","arguments":[{"name":"source","help":"Path to the source .lottie archive.","type":"Path","is_optional":false}],"options":[{"name":"output","short_name":null,"help":"Output .cua-theme path.","type":"Path","default_value":null,"is_optional":false}],"flags":[{"name":"development","short_name":null,"help":"Allow the reserved com.example development namespace.","default_value":false}],"subcommands":[]},
                    {"name":"inspect","abstract":"Inspect metadata in a compiled .cua-theme artifact.","discussion":"","arguments":[{"name":"theme","help":"Path to the compiled .cua-theme artifact.","type":"Path","is_optional":false}],"options":[],"flags":[{"name":"json","short_name":null,"help":"Emit machine-readable JSON.","default_value":false}],"subcommands":[]},
                    {"name":"preview","abstract":"Render a compiled theme's representative still frames to a directory.","discussion":"","arguments":[{"name":"theme","help":"Path to the compiled .cua-theme artifact.","type":"Path","is_optional":false}],"options":[{"name":"output","short_name":null,"help":"Preview output directory.","type":"Path","default_value":null,"is_optional":false}],"flags":[],"subcommands":[]},
                    {"name":"install","abstract":"Install a compiled theme into the current user's theme store.","discussion":"","arguments":[{"name":"theme","help":"Path to the compiled .cua-theme artifact.","type":"Path","is_optional":false}],"options":[],"flags":[],"subcommands":[]},
                    {"name":"list","abstract":"List the built-in and installed cursor themes.","discussion":"","arguments":[],"options":[],"flags":[{"name":"json","short_name":null,"help":"Emit machine-readable JSON.","default_value":false}],"subcommands":[]},
                    {"name":"uninstall","abstract":"Remove a custom theme from the current user's theme store.","discussion":"The built-in cua.default theme cannot be removed.","arguments":[{"name":"theme-id","help":"Installed custom theme id.","type":"String","is_optional":false}],"options":[],"flags":[],"subcommands":[]}
                ]
            },
            {
                "name": "cursor",
                "abstract": "Configure a session's agent cursor from the command line.",
                "discussion": "Forwards to the set_agent_cursor tool on the running daemon. Fields you leave out keep their current value.",
                "arguments": no_args,
                "options": no_options,
                "flags": no_flags,
                "subcommands": [
                    {"name":"motion","abstract":"Set the cursor's motion style, timing and effects.","discussion":"Effects take on, off, or default (the style's own choice).","arguments":[],"options":[{"name":"session","short_name":null,"help":"Public label of the session that owns the cursor.","type":"String","default_value":null,"is_optional":false},{"name":"style","short_name":null,"help":"signature_arc, spring_settle, magnetic, comet_swoop, adaptive, or classic.","type":"String","default_value":null,"is_optional":true},{"name":"timing","short_name":null,"help":"native, fitts, or fixed.","type":"String","default_value":null,"is_optional":true},{"name":"effects","short_name":null,"help":"Comma-separated name=on|off|default for trail, glow, magnet, ripple, squish.","type":"String","default_value":null,"is_optional":true},{"name":"glide-ms","short_name":null,"help":"Move duration in milliseconds for fixed timing (1430 when 0).","type":"Number","default_value":null,"is_optional":true},{"name":"socket","short_name":null,"help":"Override the daemon socket path.","type":"Path","default_value":null,"is_optional":true}],"flags":[],"subcommands":[]}
                ]
            },
            {
                "name": "dump-docs",
                "abstract": "Output machine-readable CLI and MCP documentation JSON.",
                "discussion": "Used by the docs generator to keep reference pages in sync with the live binary.",
                "arguments": no_args,
                "options": [{"name":"type","short_name":null,"help":"Which docs to emit: all, cli, or mcp.","type":"String","default_value":"all","is_optional":true}],
                "flags": [{"name":"pretty","short_name":"p","help":"Pretty-print JSON.","default_value":false}],
                "subcommands": no_subcommands
            }
        ]
    })
}

/// Examples per command path (without the `cua-driver` prefix), rendered in
/// the generated CLI reference and parsed by the docs CLI-shape lane.
const CLI_EXAMPLES: &[(&str, &[(&str, &str)])] = &[
    ("mcp", &[
        ("cua-driver mcp", "Run the stdio MCP server (what MCP clients launch)"),
        ("cua-driver mcp --allow-foreground --image-format jpeg --image-quality 75", "Allow window activation and default to JPEG screenshots"),
        ("cua-driver mcp --socket /tmp/cua-driver.sock", "Connect to a daemon on an explicit socket"),
    ]),
    ("list-tools", &[("cua-driver list-tools", "List every tool with a one-line description")]),
    ("describe", &[("cua-driver describe click", "Print a tool's description and input schema")]),
    ("call", &[
        ("cua-driver call list_apps", "Call a tool with no arguments"),
        ("cua-driver call click '{\"pid\":844,\"x\":100,\"y\":200}'", "Click at window coordinates"),
        ("cua-driver call get_window_state '{\"pid\":844,\"window_id\":10725}' --screenshot-out-file state.png", "Save the screenshot from a tool response"),
        ("cua-driver call --text list_windows", "Print a tool's text output instead of its structured JSON"),
        ("cua-driver call get_window_state '{\"pid\":844,\"window_id\":10725,\"since\":\"s0000002a\"}'", "Read only what changed since an earlier snapshot_id"),
        ("cua-driver call get_window_state '{\"pid\":844,\"window_id\":10725,\"tree_format\":\"elements\"}'", "Return the structured elements instead of the markdown tree"),
    ]),
    ("serve", &[
        ("cua-driver serve", "Run the daemon in the foreground"),
        ("cua-driver serve --permission-mode bounded --capability-manifest manifest.yaml --approve-capability-manifest", "Start a bounded daemon with a reviewed capability manifest"),
        ("cua-driver serve --no-overlay", "Run without the agent cursor overlay"),
    ]),
    ("stop", &[("cua-driver stop", "Ask the running daemon to exit")]),
    ("grant", &[("cua-driver grant", "Show active startup and live grants on the running daemon")]),
    ("grant existing-profile", &[
        ("cua-driver grant existing-profile --browser chrome --ttl 30m", "Interactively grant existing-profile attachment for Chrome for 30 minutes"),
        ("cua-driver grant existing-profile", "Interactively grant existing-profile attachment for all Chromium browsers until exit or revoke"),
    ]),
    ("grant status", &[("cua-driver grant status --json", "Show active startup and live grants as JSON")]),
    ("grant revoke", &[
        ("cua-driver grant revoke existing-profile", "Immediately revoke the active existing-profile grant"),
        ("cua-driver grant revoke existing-profile --browser chrome", "Revoke Chrome from a scoped existing-profile grant"),
    ]),
    ("revoke", &[
        ("cua-driver revoke --session 3f9c2a", "Stop and revoke one session"),
        ("cua-driver revoke --grant existing-profile", "Immediately revoke the active existing-profile grant"),
        ("cua-driver revoke --all", "Stop and revoke every live session and active grant"),
    ]),
    ("status", &[("cua-driver status", "Check whether the daemon is running")]),
    ("sessions", &[("cua-driver sessions --json", "List live sessions as JSON")]),
    ("sessions list", &[("cua-driver sessions list", "List live sessions")]),
    ("permissions", &[("cua-driver permissions", "Report Accessibility and Screen Recording status")]),
    ("permissions status", &[("cua-driver permissions status --json", "Report the grants as JSON")]),
    ("permissions grant", &[("cua-driver permissions grant", "Request the grants for CuaDriver.app")]),
    ("permissions vnc", &[("cua-driver permissions vnc shot screen.png", "Save the screen of $CUA_VNC_SERVER")]),
    ("permissions vnc shot", &[("cua-driver permissions vnc shot screen.png --server mac.local", "Save the remote Mac's screen")]),
    ("permissions vnc click", &[("cua-driver permissions vnc click 640 412 --label \"CuaDriver: Accessibility\"", "Turn on a switch and log it")]),
    ("permissions vnc type-env", &[("cua-driver permissions vnc type-env VM_PASSWORD", "Type a password the owner gave you")]),
    ("connect", &[
        ("cua-driver connect", "Connect every agent found on this computer"),
        ("cua-driver connect --client claude --dry-run", "Show what would change for Claude Code"),
        ("cua-driver connect --json", "Print the result for each agent as JSON"),
        ("cua-driver connect --replace", "Switch agents that use another Cua Driver to this one"),
    ]),
    ("mcp-config", &[
        ("cua-driver mcp-config", "Print a generic mcpServers entry"),
        ("cua-driver mcp-config --client codex", "Print setup for Codex and install its skill pack"),
        ("cua-driver mcp-config --client codex --no-skills", "Print setup for Codex only"),
    ]),
    ("recording", &[("cua-driver recording", "Print the current recording state")]),
    ("recording start", &[
        ("cua-driver recording start ~/cua-trajectories/demo1", "Record turns into a directory"),
        ("cua-driver recording start ~/cua-trajectories/demo1 --video", "Also record recording.mp4 for `recording render`"),
    ]),
    ("recording stop", &[("cua-driver recording stop", "Stop recording")]),
    ("recording status", &[("cua-driver recording status", "Print the recording state")]),
    ("recording render", &[("cua-driver recording render ~/cua-trajectories/demo1 demo1.mp4", "Render a recorded trajectory to MP4")]),
    ("config", &[("cua-driver config", "Print the full config")]),
    ("config show", &[("cua-driver config show", "Print the full config")]),
    ("config get", &[("cua-driver config get max_image_dimension", "Print one key")]),
    ("config set", &[
        ("cua-driver config set image.format jpeg", "Default to JPEG screenshots in new packed MCP sessions"),
        ("cua-driver config set image.quality 75", "Set the default JPEG quality"),
        ("cua-driver config set max_image_dimension 1568", "Downscale screenshots to at most 1568 px"),
        ("cua-driver config set cursor.motion.style magnetic", "Make magnetic the default cursor motion for new sessions"),
        ("cua-driver config set cursor.motion.timing fitts", "Scale cursor move time with distance and target size"),
        ("cua-driver config set cursor.motion.timing native", "Drop the 600 ms floor of the default steady timing"),
        ("cua-driver config set cursor.motion.effects.trail true", "Turn the cursor trail on by default"),
        ("cua-driver config set get_window_state.max_elements 2000", "Walk up to 2000 nodes when a read omits max_elements"),
    ]),
    ("config reset", &[("cua-driver config reset", "Restore the defaults")]),
    ("telemetry", &[("cua-driver telemetry status", "Show the effective telemetry setting")]),
    ("telemetry enable", &[("cua-driver telemetry enable", "Enable telemetry")]),
    ("telemetry disable", &[("cua-driver telemetry disable", "Disable every telemetry request")]),
    ("telemetry status", &[("cua-driver telemetry status --json", "Show the setting as JSON")]),
    ("telemetry reset-id", &[("cua-driver telemetry reset-id", "Erase the installation ID")]),
    ("telemetry inspect", &[("cua-driver telemetry inspect cua_driver_cli_completed --json", "Show the payload of one event without sending it")]),
    ("check-update", &[
        ("cua-driver check-update", "Check for a newer release"),
        ("cua-driver check-update --json --no-cache", "Check now, as JSON"),
    ]),
    ("update", &[
        ("cua-driver update", "Check and print the install command"),
        ("cua-driver update --apply", "Install the latest release"),
    ]),
    ("channel", &[("cua-driver channel", "Show the selected release channel")]),
    ("channel status", &[("cua-driver channel status --json", "Show the channels as JSON")]),
    ("channel set", &[("cua-driver channel set nightly", "Follow nightly builds (then run update --apply)")]),
    ("doctor", &[
        ("cua-driver doctor", "Run the diagnostic probes"),
        ("cua-driver doctor --json", "Emit the probe report as JSON"),
        ("cua-driver doctor --fix", "macOS: make macOS forget extra copies of the app (deletes no files)"),
    ]),
    ("test", &[
        ("cua-driver test", "Run the diagnostic probes"),
        ("cua-driver test --json", "Emit the probe report as JSON"),
    ]),
    ("diagnose", &[("cua-driver diagnose", "Print the probe report to paste into an issue")]),
    ("autostart", &[("cua-driver autostart status", "Check the autostart entry")]),
    ("autostart enable", &[("cua-driver autostart enable", "Start the daemon at every logon")]),
    ("autostart disable", &[("cua-driver autostart disable", "Remove the autostart entry")]),
    ("autostart status", &[("cua-driver autostart status", "Check the autostart entry")]),
    ("autostart kick", &[("cua-driver autostart kick", "Start the entry now")]),
    ("kwin-capture", &[("cua-driver kwin-capture", "Show whether exact KWin window capture is on")]),
    ("kwin-capture status", &[("cua-driver kwin-capture status", "Show the setting, the desktop entry and the Cua KWin helper")]),
    ("kwin-capture on", &[("cua-driver kwin-capture on", "Turn exact KWin window capture on")]),
    ("kwin-capture off", &[("cua-driver kwin-capture off", "Turn exact KWin window capture off")]),
    ("skills", &[("cua-driver skills", "Report skill-pack state")]),
    ("skills install", &[
        ("cua-driver skills install", "Install the skill pack and link detected agents"),
        ("cua-driver skills install --from=main", "Install the latest skill pack from main"),
    ]),
    ("skills update", &[("cua-driver skills update", "Refresh the skill pack and links")]),
    ("skills uninstall", &[("cua-driver skills uninstall --all", "Remove the links and the local copy")]),
    ("skills status", &[("cua-driver skills status", "Report skill-pack and link state")]),
    ("skills path", &[("cua-driver skills path", "Print the skill-pack path")]),
    ("perception", &[("cua-driver perception install", "Install the optional visual parser")]),
    ("perception install", &[
        ("cua-driver perception install", "Install the release this Driver was built for"),
        ("cua-driver perception install --local cua-perception.tar.gz", "Install a bundle you built"),
    ]),
    ("perception status", &[("cua-driver perception status --json", "Report the installed bundle as JSON")]),
    ("perception remove", &[("cua-driver perception remove", "Delete the installed bundle")]),
    ("perception parse", &[("cua-driver perception parse --image screen.png --capture capture.json --json", "Parse a PNG into visual regions")]),
    ("manifest", &[("cua-driver manifest --pretty", "Print the CLI surface as JSON")]),
    ("cursor-theme", &[("cua-driver cursor-theme list", "List cursor themes")]),
    ("cursor", &[("cua-driver cursor motion --session demo --style magnetic", "Use the magnetic cursor motion")]),
    ("cursor motion", &[
        ("cua-driver cursor motion --session demo --style comet_swoop", "Use the comet swoop cursor motion"),
        ("cua-driver cursor motion --session demo --timing fixed --glide-ms 900", "Make every move take 900 ms"),
        ("cua-driver cursor motion --session demo --effects trail=off,ripple=default", "Turn off the trail and reset the click ripple"),
    ]),
    ("cursor-theme validate", &[("cua-driver cursor-theme validate my-cursor.lottie", "Validate a source archive")]),
    ("cursor-theme build", &[("cua-driver cursor-theme build my-cursor.lottie --output my-cursor.cua-theme", "Compile a theme")]),
    ("cursor-theme inspect", &[("cua-driver cursor-theme inspect my-cursor.cua-theme --json", "Print a theme's metadata")]),
    ("cursor-theme preview", &[("cua-driver cursor-theme preview my-cursor.cua-theme --output preview", "Render still frames")]),
    ("cursor-theme install", &[("cua-driver cursor-theme install my-cursor.cua-theme", "Install a theme")]),
    ("cursor-theme list", &[("cua-driver cursor-theme list --json", "List themes as JSON")]),
    ("cursor-theme uninstall", &[("cua-driver cursor-theme uninstall com.example.my-cursor", "Remove an installed theme")]),
    ("dump-docs", &[("cua-driver dump-docs --type cli --pretty", "Print the CLI documentation JSON")]),
];

/// Adds `examples` to every command in the docs JSON (by command path).
fn attach_cli_examples(docs: &mut serde_json::Value) {
    fn walk(cmds: &mut serde_json::Value, parents: &str) {
        let Some(cmds) = cmds.as_array_mut() else {
            return;
        };
        for cmd in cmds {
            let name = cmd["name"].as_str().unwrap_or_default().to_owned();
            let path = if parents.is_empty() {
                name
            } else {
                format!("{parents} {name}")
            };
            if let Some((_, examples)) = CLI_EXAMPLES.iter().find(|(p, _)| *p == path) {
                cmd["examples"] = examples
                    .iter()
                    .map(|(command, description)| {
                        serde_json::json!({"command": command, "description": description})
                    })
                    .collect();
            }
            walk(&mut cmd["subcommands"], &path);
        }
    }
    walk(&mut docs["commands"], "");
}

/// Output documentation as JSON.  `doc_type` is one of:
/// - `"mcp"` — only MCP tool docs (`{version, tools: [...]}`)
/// - `"cli"` — CLI docs
/// - `"all"` — `{cli, mcp}` matching Swift `CombinedDocs`
pub fn run_dump_docs_with_type(tools_list: &serde_json::Value, pretty: bool, doc_type: &str) {
    // Each MCP tool: `{name, description, input_schema}` (Swift's MCPToolDoc
    // shape — Rust adds read_only/destructive/idempotent as intentional
    // extras).
    let tools: Vec<serde_json::Value> = tools_list
        .get("tools")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .map(|tool| {
            let annotations = tool.get("annotations").unwrap_or(&serde_json::Value::Null);
            serde_json::json!({
                "name":         tool.get("name").cloned().unwrap_or(serde_json::Value::Null),
                "description":  tool.get("description").cloned().unwrap_or(serde_json::Value::String(String::new())),
                "input_schema": tool.get("inputSchema").cloned().unwrap_or_else(|| serde_json::json!({"type": "object"})),
                "read_only":    annotations.get("readOnlyHint").cloned().unwrap_or(serde_json::Value::Bool(false)),
                "destructive":  annotations.get("destructiveHint").cloned().unwrap_or(serde_json::Value::Bool(false)),
                "idempotent":   annotations.get("idempotentHint").cloned().unwrap_or(serde_json::Value::Bool(false)),
            })
        })
        .collect();
    let mcp = serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "tools":   tools,
    });

    let cli_docs = cli_docs_json();

    let doc = match doc_type {
        "cli" => cli_docs,
        "mcp" => mcp,
        _ => serde_json::json!({ "cli": cli_docs, "mcp": mcp }),
    };
    let out = if pretty {
        serde_json::to_string_pretty(&doc)
    } else {
        serde_json::to_string(&doc)
    };
    println!("{}", out.unwrap_or_else(|_| "{}".into()));
}

/// Print a tool-level error (`isError` result) to stderr and exit 1, so a
/// rejected `config set` never reports success.
fn exit_on_tool_error(result: &serde_json::Value) {
    if result.get("isError").and_then(serde_json::Value::as_bool) != Some(true) {
        return;
    }
    let message = result
        .get("content")
        .and_then(serde_json::Value::as_array)
        .and_then(|items| {
            items
                .iter()
                .find_map(|item| item.get("text").and_then(serde_json::Value::as_str))
        })
        .unwrap_or("set_config failed");
    eprintln!("{message}");
    exit(1);
}

/// `cua-driver config [show|get|set|reset] [key] [value]`
///
/// Thin daemon-only wrapper around the `get_config` / `set_config` tools.
pub fn run_config_cmd(
    subcommand: Option<&str>,
    key: Option<&str>,
    value: Option<&str>,
    socket: Option<&str>,
) {
    let socket_path = socket
        .map(str::to_owned)
        .unwrap_or_else(crate::serve::default_socket_path);

    require_daemon(&socket_path, || {
        format!(
            "Cua Driver daemon is not running on {socket_path}.\n{}",
            daemon_start_hint(&socket_path)
        )
    });

    let call = |tool: &str, args: serde_json::Value| -> serde_json::Value {
        let req = crate::serve::DaemonRequest {
            method: "call".into(),
            name: Some(tool.to_owned()),
            args: Some(args),
            session_id: None,
            observation_origin: Some(crate::serve::ToolObservationOrigin::Direct),
            client_kind: Some(cua_driver_core::daemon::DaemonClientKind::Cli),
        };
        let response = crate::serve::send_request(&socket_path, &req).unwrap_or_else(|error| {
            eprintln!("Cua Driver daemon request on {socket_path} failed: {error}");
            exit(1);
        });
        if !response.ok {
            eprintln!(
                "{}",
                response
                    .error
                    .unwrap_or_else(|| format!("daemon rejected {tool}"))
            );
            exit(response.exit_code.unwrap_or(1));
        }
        response.result.unwrap_or_else(|| {
            eprintln!("{tool}: daemon returned no result");
            exit(1);
        })
    };

    let get_config = || -> serde_json::Value {
        let result = call("get_config", serde_json::json!({}));
        result.get("structuredContent").cloned().unwrap_or_else(|| {
            eprintln!("get_config: no structured content returned");
            exit(1);
        })
    };

    match subcommand.unwrap_or("show") {
        "show" | "" => {
            let config = get_config();
            println!(
                "{}",
                serde_json::to_string_pretty(&config).unwrap_or_else(|_| config.to_string())
            );
        }

        "get" => {
            let key = match key {
                Some(k) => k,
                None => {
                    eprintln!("Usage: cua-driver config get <key>");
                    eprintln!("Keys: max_image_dimension, image.format, image.quality, version, platform, get_window_state.max_elements, get_window_state.max_depth, get_window_state.timeout_ms, cursor.motion.style, cursor.motion.timing, cursor.badges, cursor.float, cursor.halo, cursor.rotate");
                    exit(64);
                }
            };
            let config = get_config();
            // Support dotted key paths like "agent_cursor.enabled".
            let v = if key.contains('.') {
                key.split('.')
                    .try_fold(&config, |node, part| node.get(part))
                    .cloned()
            } else {
                config.get(key).cloned()
            };
            if let Some(v) = v {
                println!(
                    "{}",
                    match &v {
                        serde_json::Value::String(s) => s.clone(),
                        other => other.to_string(),
                    }
                );
            } else {
                eprintln!("Unknown config key: {key}");
                eprintln!("Available keys: max_image_dimension, image.format, image.quality, version, platform, get_window_state.max_elements, get_window_state.max_depth, get_window_state.timeout_ms, agent_cursor.enabled, cursor.motion.style, cursor.motion.timing, cursor.motion.effects, cursor.badges, cursor.float, cursor.halo, cursor.rotate");
                exit(64);
            }
        }

        "set" => {
            let key = match key {
                Some(k) => k,
                None => {
                    eprintln!("Usage: cua-driver config set <key> <value>");
                    exit(64);
                }
            };
            let value = match value {
                Some(v) => v,
                None => {
                    eprintln!("Usage: cua-driver config set {key} <value>");
                    exit(64);
                }
            };
            // Parse value: try JSON, fall back to string.
            let parsed_value: serde_json::Value = serde_json::from_str(value)
                .unwrap_or_else(|_| serde_json::Value::String(value.to_owned()));
            let set_args = serde_json::json!({ key: parsed_value });
            let result = call("set_config", set_args);
            exit_on_tool_error(&result);
            println!("Config updated.");
            let config = get_config();
            println!(
                "{}",
                serde_json::to_string_pretty(&config).unwrap_or_else(|_| config.to_string())
            );
        }

        "reset" => {
            // The set_config tool keeps existing values if keys are absent,
            // so we send the known defaults explicitly.
            let defaults = serde_json::json!({
                "max_image_dimension": 0
            });
            exit_on_tool_error(&call("set_config", defaults));
            // Also clear the saved cursor motion defaults, badge mode,
            // opt-in cursor extras, image and get_window_state walk defaults.
            exit_on_tool_error(&call(
                "set_config",
                serde_json::json!({
                    "image.format": "default",
                    "image.quality": "default",
                    "cursor.motion": "default",
                    "cursor.badges": "default",
                    "cursor.float": "default",
                    "cursor.halo": "default",
                    "cursor.rotate": "default",
                    "get_window_state.max_elements": "default",
                    "get_window_state.max_depth": "default",
                    "get_window_state.timeout_ms": "default",
                }),
            ));
            println!("Config reset to defaults.");
            let config = get_config();
            println!(
                "{}",
                serde_json::to_string_pretty(&config).unwrap_or_else(|_| config.to_string())
            );
        }

        other => {
            eprintln!("Unknown config subcommand '{other}'. Valid: show, get <key>, set <key> <value>, reset");
            exit(64);
        }
    }
}

/// `cua-driver doctor` — run platform-aware diagnostic probes and emit a
/// structured report.
///
/// See [`crate::doctor`] for the probe catalog. Output is plain text by
/// default; `--json` switches to a machine-readable shape for scripting.
/// `--fix` (macOS) also makes LaunchServices forget every other copy of the
/// app; it never deletes a file.
/// Exit code is `0` when every probe is `[ok]` or `[warn]`, non-zero when
/// at least one `[err]` probe failed (e.g. the binary cannot resolve its
/// own install dir).
pub fn run_doctor_cmd(json: bool, fix: bool) {
    let report = crate::doctor::run(fix);

    if json {
        let val = report.to_json();
        let out = serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string());
        println!("{out}");
    } else {
        print!("{}", report.to_text());
    }

    if report.has_errors() {
        exit(1);
    }
}

// ── helpers ──────────────────────────────────────────────────────────────────

/// Read JSON from stdin when stdin is a pipe (non-interactive). Returns `None`
/// when stdin is a terminal or the input isn't valid JSON.
/// Matches Swift's "If omitted, reads from stdin when stdin is a pipe."
///
/// Strips a leading UTF-8 BOM (`U+FEFF`, bytes `EF BB BF`) before parsing.
/// Without this, payloads written via PowerShell 5.1's
/// `Set-Content -Encoding utf8` (which silently prepends a BOM) parse as
/// invalid JSON and the call falls through to default-args, producing
/// confusing "Missing required integer field" errors despite the caller
/// having sent a valid-looking payload. See the 2026-05-23 dogfood journal.
fn read_stdin_json() -> Option<serde_json::Value> {
    use std::io::{self, IsTerminal, Read};
    let stdin = io::stdin();
    if stdin.is_terminal() {
        return None;
    }
    let mut buf = String::new();
    stdin.lock().read_to_string(&mut buf).ok()?;
    let trimmed = buf.trim();
    // U+FEFF is one character (3 bytes UTF-8) — `str::strip_prefix` matches by
    // chars, so a single `'\u{feff}'` is the right comparand.
    let stripped = trimmed.strip_prefix('\u{feff}').unwrap_or(trimmed);
    serde_json::from_str(stripped).ok()
}

fn first_sentence(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let flat: String = trimmed
        .split("\n\n")
        .next()
        .unwrap_or(trimmed)
        .split('\n')
        .collect::<Vec<_>>()
        .join(" ");
    let mut sentence = String::new();
    let mut prev = ' ';
    for ch in flat.chars() {
        if (prev == '.' || prev == '?' || prev == '!') && ch == ' ' {
            break;
        }
        sentence.push(ch);
        prev = ch;
    }
    let mut s = sentence.trim().to_string();
    if s.ends_with('.') {
        s.pop();
    }
    s
}

#[cfg(test)]
mod tests {
    /// #7285: pasting the Hermes snippet under an existing `mcp_servers`
    /// mapping must leave one valid mapping holding both servers, not a
    /// duplicate top-level key that Hermes' YAML loader rejects.
    #[test]
    fn hermes_snippet_merges_into_existing_mcp_servers() {
        let binary = r"C:\Users\o'neil\cua-driver.exe";
        let snippet = super::hermes_mcp_config_snippet(binary);
        let existing =
            "model: x\nmcp_servers:\n  telegram:\n    command: telegram-mcp\n    args: []\n";
        let fresh = "model: x\nmcp_servers:\n";

        for base in [existing, fresh] {
            let merged = format!("{base}{snippet}");
            let config: serde_yaml_ng::Value = serde_yaml_ng::from_str(&merged)
                .unwrap_or_else(|error| panic!("{error}\n{merged}"));
            let entry = &config["mcp_servers"]["cua-driver"];
            assert_eq!(entry["command"].as_str(), Some(binary), "{merged}");
            assert_eq!(entry["args"][0].as_str(), Some("mcp"), "{merged}");
            assert_eq!(config["model"].as_str(), Some("x"), "{merged}");
        }
        let merged: serde_yaml_ng::Value =
            serde_yaml_ng::from_str(&format!("{existing}{snippet}")).unwrap();
        assert_eq!(
            merged["mcp_servers"]["telegram"]["command"].as_str(),
            Some("telegram-mcp")
        );
        assert!(
            !snippet.lines().any(|line| line.starts_with("mcp_servers")),
            "snippet must not repeat the top-level key:\n{snippet}"
        );
    }

    #[test]
    fn launch_reasons_are_closed_labels() {
        assert_eq!(
            timeout_reason("/nonexistent/cua-driver-test.sock").telemetry_value(),
            "socket_never_appeared"
        );
        let present = std::env::temp_dir();
        assert_eq!(
            timeout_reason(present.to_str().unwrap()).telemetry_value(),
            "socket_not_answering"
        );
    }

    #[test]
    fn wait_for_daemon_listening_zero_timeout_returns_false() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("missing.sock");
        assert!(!super::wait_for_daemon_listening(
            socket.to_str().unwrap(),
            0
        ));
    }

    /// A result whose text says more than its structured content.
    fn prose_result() -> serde_json::Value {
        serde_json::json!({
            "content": [{"type": "text", "text": "# Drag\nPress, move, release."}],
            "structuredContent": {"topic": "drag", "platform": "macOS"}
        })
    }

    #[test]
    fn call_output_defaults_to_structured_json_and_leaves_text_out() {
        let out = super::render_call_stdout(&prose_result(), None, false).unwrap();
        let printed: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(printed["topic"], "drag");
        assert!(!out.contains("Press, move, release."));
    }

    #[test]
    fn call_text_flag_prints_the_text_blocks_instead_of_structured_json() {
        let out = super::render_call_stdout(&prose_result(), None, true).unwrap();
        assert_eq!(out, "# Drag\nPress, move, release.");
    }

    #[test]
    fn call_text_flag_joins_several_text_blocks_and_skips_other_content() {
        let result = serde_json::json!({
            "content": [
                {"type": "text", "text": "first"},
                {"type": "image", "data": "AAAA", "mimeType": "image/png"},
                {"type": "text", "text": "second"}
            ],
            "structuredContent": {"ok": true}
        });
        let out = super::render_call_stdout(&result, None, true).unwrap();
        assert_eq!(out, "first\nsecond");
    }

    #[test]
    fn call_text_flag_falls_back_to_structured_json_when_there_is_no_text() {
        let result = serde_json::json!({"structuredContent": {"x": 1, "y": 2}});
        let out = super::render_call_stdout(&result, None, true).unwrap();
        let printed: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(printed, serde_json::json!({"x": 1, "y": 2}));
    }

    #[test]
    fn call_output_without_structured_content_prints_the_text() {
        let result = serde_json::json!({
            "content": [{"type": "text", "text": "one"}, {"type": "text", "text": "two"}]
        });
        assert_eq!(
            super::render_call_stdout(&result, None, false).unwrap(),
            "one\ntwo"
        );
    }

    #[test]
    fn call_output_with_nothing_printable_prints_nothing() {
        let result = serde_json::json!({"content": []});
        assert!(super::render_call_stdout(&result, None, false).is_none());
        assert!(super::render_call_stdout(&result, None, true).is_none());
    }

    #[test]
    fn call_output_still_merges_the_image_into_structured_json() {
        let result = serde_json::json!({"structuredContent": {"snapshot_id": "s1"}});
        let image = Some(("QUJD".to_owned(), "image/png".to_owned()));
        let out = super::render_call_stdout(&result, image, false).unwrap();
        let printed: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(printed["snapshot_id"], "s1");
        assert_eq!(printed["screenshot_png_b64"], "QUJD");
        assert_eq!(printed["screenshot_mime_type"], "image/png");
    }

    #[test]
    fn cli_docs_json_examples_cover_every_command() {
        fn find<'a>(cmds: &'a serde_json::Value, name: &str) -> Option<&'a serde_json::Value> {
            cmds.as_array()?.iter().find(|c| c["name"] == name)
        }
        fn walk(
            cmds: &serde_json::Value,
            parents: &str,
            root: &serde_json::Value,
            seen: &mut usize,
        ) {
            for cmd in cmds.as_array().unwrap() {
                let name = cmd["name"].as_str().unwrap();
                let path = if parents.is_empty() {
                    name.to_owned()
                } else {
                    format!("{parents} {name}")
                };
                let examples = cmd["examples"]
                    .as_array()
                    .unwrap_or_else(|| panic!("{path} has no examples"));
                assert!(!examples.is_empty(), "{path} has no examples");
                for example in examples {
                    let command = example["command"].as_str().unwrap();
                    assert!(command.starts_with("cua-driver "), "{command}");
                    assert!(
                        !command.contains('\u{2014}')
                            && !example["description"]
                                .as_str()
                                .unwrap_or("")
                                .contains('\u{2014}')
                    );
                    // The example's subcommand path must exist in the docs.
                    let words: Vec<&str> = command.split_whitespace().skip(1).collect();
                    let mut node = &root["commands"];
                    let mut matched = Vec::new();
                    for word in words.iter().take_while(|w| !w.starts_with('-')) {
                        match find(node, word) {
                            Some(sub) => {
                                matched.push(*word);
                                node = &sub["subcommands"];
                            }
                            None => break,
                        }
                    }
                    assert!(!matched.is_empty(), "{command}: unknown command");
                    assert!(
                        path.starts_with(&matched.join(" "))
                            || matched.join(" ").starts_with(&path),
                        "{command} is listed under {path}"
                    );
                    // Every --flag the example passes is documented on that command.
                    let mut docs_cmd = find(&root["commands"], matched[0]).unwrap();
                    for w in &matched[1..] {
                        docs_cmd = find(&docs_cmd["subcommands"], w).unwrap();
                    }
                    let known = |flag: &str| {
                        ["options", "flags"].iter().any(|k| {
                            docs_cmd[*k]
                                .as_array()
                                .is_some_and(|a| a.iter().any(|o| o["name"] == flag))
                        })
                    };
                    for word in &words {
                        if let Some(flag) = word.strip_prefix("--") {
                            let flag = flag.split('=').next().unwrap();
                            assert!(
                                known(flag),
                                "{command}: --{flag} is not documented on {}",
                                matched.join(" ")
                            );
                        }
                    }
                    *seen += 1;
                }
                walk(&cmd["subcommands"], &path, root, seen);
            }
        }
        let docs = super::cli_docs_json();
        let mut seen = 0;
        walk(&docs["commands"], "", &docs, &mut seen);
        assert!(seen > 0);
        // Every example path names a documented command.
        for (path, _) in super::CLI_EXAMPLES {
            let mut node = &docs["commands"];
            for word in path.split(' ') {
                node = &find(node, word)
                    .unwrap_or_else(|| panic!("CLI_EXAMPLES path {path} is not documented"))
                    ["subcommands"];
            }
        }
        let codes: Vec<i64> = docs["exit_codes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["code"].as_i64().unwrap())
            .collect();
        assert_eq!(codes, vec![0, 1, 2, 64]);
    }

    #[test]
    fn cli_docs_default_subcommands_exist() {
        let docs = super::cli_docs_json();
        for (name, default) in super::CLI_DEFAULT_SUBCOMMANDS {
            let cmd = docs["commands"]
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["name"] == *name)
                .unwrap_or_else(|| panic!("no command {name}"));
            assert!(
                cmd["subcommands"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|s| s["name"] == *default),
                "{name} has no {default} subcommand"
            );
            assert_eq!(cmd["default_subcommand"], *default);
        }
    }

    #[test]
    fn cli_docs_json_lists_every_subcommand() {
        let names = |cmds: &serde_json::Value, key: &str| -> std::collections::BTreeSet<String> {
            cmds.as_array()
                .unwrap()
                .iter()
                .map(|c| c[key].as_str().unwrap().to_owned())
                .collect()
        };
        let docs = names(&super::cli_docs_json()["commands"], "name");
        let manifest = names(&super::build_manifest()["subcommands"], "name");
        let mut help: std::collections::BTreeSet<String> = super::HELP_SUBCOMMANDS
            .iter()
            .map(|s| s.to_string())
            .collect();
        help.insert("dump-docs".to_owned());
        assert_eq!(docs, help, "cli_docs_json vs --help");
        assert_eq!(manifest, help, "manifest catalog vs --help");
        // Every positional the dispatcher routes to a command resolves to one.
        for name in &help {
            let args = vec![name.clone()];
            assert!(
                super::finite_command(&args).is_some()
                    || matches!(name.as_str(), "mcp" | "serve" | "telemetry"),
                "{name} is not dispatched"
            );
        }
    }

    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn cursor_motion_builds_set_agent_cursor_args() {
        let argv = args(&[
            "cursor",
            "motion",
            "--session",
            "demo",
            "--style",
            "dubins-glide",
            "--timing",
            "fixed",
            "--effects",
            "trail=on,ripple=default",
            "--glide-ms",
            "900",
        ]);
        assert_eq!(
            cursor_motion_args(&argv).unwrap(),
            serde_json::json!({
                "session": "demo",
                "motion": {
                "style": "classic",
                "timing": "fixed",
                "effects": {"trail": true, "ripple": null},
                "glide_duration_ms": 900.0
                }
            })
        );
        assert_eq!(finite_command(&argv), Some("call"));
        let parsed: cua_driver_contract::SetAgentCursorInput =
            serde_json::from_value(cursor_motion_args(&argv).unwrap()).unwrap();
        assert_eq!(
            parsed.motion.unwrap().style,
            Some(cua_driver_contract::CursorMotionStyle::Classic)
        );
    }

    #[test]
    fn cursor_motion_rejects_bad_flags() {
        for argv in [
            &["cursor", "motion", "--style", "magnetic"][..],
            &["cursor", "motion", "--session", "s", "--style", "zigzag"],
            &["cursor", "motion", "--session", "s", "--timing", "slow"],
            &[
                "cursor",
                "motion",
                "--session",
                "s",
                "--effects",
                "sparkle=on",
            ],
            &[
                "cursor",
                "motion",
                "--session",
                "s",
                "--effects",
                "trail=maybe",
            ],
            &["cursor", "motion", "--session", "s", "--glide-ms", "fast"],
        ] {
            assert!(cursor_motion_args(&args(argv)).is_err(), "{argv:?}");
        }
    }

    #[test]
    fn only_transports_skip_the_finite_broken_pipe_contract() {
        for transport in [
            &[][..],
            &["mcp"],
            &["serve"],
            &["serve", "--socket", "/tmp/s"],
        ] {
            assert!(
                is_long_lived_transport_command(&args(transport)),
                "{transport:?}"
            );
        }
        for finite in [
            &["status"][..],
            &["list-tools"],
            &["describe", "click"],
            &["dump-docs", "--type", "cli"],
            &["perception", "install"],
            &["telemetry", "status"],
            &["click", "{}"],
            &["--help"],
            &["mcp", "--help"],
            &["--version"],
        ] {
            assert!(
                !is_long_lived_transport_command(&args(finite)),
                "{finite:?}"
            );
        }
    }

    #[test]
    fn pid_locks_mcp_to_the_live_computer_tool() {
        use crate::live::Grant;
        // Without --pid (or the live spelling), mcp keeps its ordinary parser.
        for ordinary in [
            &[][..],
            &["mcp"],
            &["mcp", "--direct"],
            &["mcp", "--live"],
            &["mcp", "--foreground"],
            &["mcp", "--socket", "/tmp/s", "--text-only"],
            &["serve", "--live"],
            &["--embedded", "mcp", "--live"],
            &["status", "--pid", "5"],
        ] {
            assert_eq!(parse_live(&args(ordinary)), None, "{ordinary:?}");
        }
        for (argv, pid, foreground) in [
            (&["mcp", "--pid", "5"][..], 5, false),
            // --live stays a silent alias.
            (&["mcp", "--live", "--pid", "5"], 5, false),
            (
                &["mcp", "--direct", "--foreground", "--live", "--pid", "7"],
                7,
                true,
            ),
            (
                &["live", "--pid", "2147483647", "--foreground"],
                2147483647,
                true,
            ),
        ] {
            let grant = Grant {
                pid: Some(pid),
                foreground,
                ..Default::default()
            };
            assert_eq!(parse_live(&args(argv)), Some(Ok(grant)), "{argv:?}");
            assert!(is_long_lived_transport_command(&args(argv)), "{argv:?}");
        }
        assert_eq!(
            parse_live(&args(&["mcp", "--pid", "5", "--help"])),
            Some(Err(None))
        );
        let pid = "--pid needs a process id from 1 to 2147483647";
        for (argv, error) in [
            (&["live"][..], "--pid PID is required"),
            (&["live", "--pid", "0"], pid),
            (&["mcp", "--pid", "2147483648"], pid),
            (&["mcp", "--live", "--pid"], pid),
            (
                &["mcp", "--pid", "5", "--socket", "/tmp/s"],
                "--socket is unavailable: live mode owns its runtime",
            ),
            (
                &["mcp", "--text-only", "--pid", "5"],
                "--text-only is unavailable: live mode returns window images",
            ),
            (
                &["mcp", "--pid", "5", "--grant", "existing-profile"],
                "--grant is not a live option",
            ),
            (
                &["mcp", "--legacy-mcp", "--pid", "5"],
                "--legacy-mcp is not a live option",
            ),
            (
                &["--embedded", "mcp", "--pid", "5"],
                "--embedded is not a live option",
            ),
            (
                &["live", "--direct", "--pid", "5"],
                "--direct is not a live option",
            ),
            (&["mcp", "--pid", "5", "--pid", "6"], "--pid given twice"),
        ] {
            let error = Some(Err(Some(error.to_owned())));
            assert_eq!(parse_live(&args(argv)), error, "{argv:?}");
        }
    }

    #[test]
    fn packed_session_preferences_keep_default_runtime_and_validate_values() {
        let parse = |argv: &[&str]| {
            let argv = args(argv);
            mcp_command(&argv, flag_value(&argv, "--socket"), Vec::new())
        };
        let options = [
            "mcp",
            "--allow-foreground",
            "--image-format",
            "jpeg",
            "--image-quality=75",
        ];
        assert_eq!(options_error(&options), None);
        let Command::Mcp {
            live: Some(grant),
            direct,
            ..
        } = parse(&options).unwrap()
        else {
            panic!("expected packed MCP");
        };
        assert!(!direct && grant.allow_foreground && !grant.foreground);
        assert_eq!(
            grant.image,
            ImageDefaults {
                format: Some(ImageFormat::Jpeg),
                quality: Some(75)
            }
        );
        let locked = parse_live(&args(&[
            "mcp",
            "--pid",
            "11",
            "--image-format=jpeg",
            "--image-quality",
            "75",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(locked.pid, Some(11));
        assert_eq!(locked.image, grant.image);
        for (flag, value) in [
            ("--image-format", "jpg"),
            ("--image-format", ""),
            ("--image-quality", "0"),
            ("--image-quality", "96"),
            ("--image-quality", "-1"),
            ("--image-quality", "1.5"),
        ] {
            assert!(parse(&["mcp", flag, value]).err().unwrap().contains(flag));
            assert!(parse_live(&args(&["mcp", "--pid", "11", flag, value]))
                .unwrap()
                .is_err());
        }
        for flag in ["--legacy-mcp", "--text-only", "--embedded"] {
            assert!(parse(&["mcp", flag, "--image-format", "jpeg"]).is_err());
            assert!(parse(&["mcp", flag, "--allow-foreground"]).is_err());
        }
        let Command::Mcp {
            socket: Some(socket),
            live: Some(socket_grant),
            direct,
            legacy,
            ..
        } = parse(&[
            "mcp",
            "--socket=/tmp/s",
            "--allow-foreground",
            "--image-format",
            "jpeg",
            "--image-quality=75",
        ])
        .unwrap()
        else {
            panic!("expected packed MCP with explicit --socket");
        };
        assert_eq!(socket, "/tmp/s");
        assert!(!direct && !legacy && socket_grant.allow_foreground && !socket_grant.foreground);
        assert_eq!(socket_grant.image, grant.image);
        assert!(parse(&["mcp", "--image-quality=1", "--image-quality", "95"]).is_err());
    }

    #[test]
    fn foreground_direct_warning_targets_macos_implicit_direct_only() {
        let warning = foreground_direct_warning(true, true, false, false)
            .expect("macOS --foreground without --direct/--live must warn");
        assert!(warning.contains("--allow-foreground"), "{warning}");
        assert!(warning.contains("CuaDriver.app"), "{warning}");
        assert!(warning.contains("--direct"), "{warning}");
        // Non-macOS, missing --foreground, or explicit --direct/--live stay silent.
        assert_eq!(foreground_direct_warning(false, true, false, false), None);
        assert_eq!(foreground_direct_warning(true, false, false, false), None);
        assert_eq!(foreground_direct_warning(true, true, true, false), None);
        assert_eq!(foreground_direct_warning(true, true, false, true), None);
    }

    #[test]
    fn unscoped_mcp_flags_choose_the_packed_or_legacy_surface() {
        use crate::live::Grant;
        let parse = |argv: &[&str]| {
            let argv = args(argv);
            mcp_command(&argv, flag_value(&argv, "--socket"), Vec::new())
        };
        for (argv, live, legacy, direct) in [
            (&["mcp"][..], None, false, false),
            (&["mcp", "--direct"], None, false, true),
            (&["mcp", "--legacy-mcp"], None, true, false),
            (&["mcp", "--direct", "--legacy-mcp"], None, true, true),
            (&["mcp", "--live"], Some(Grant::default()), false, true),
            (
                &["mcp", "--foreground", "--grant", "existing-profile"],
                Some(Grant {
                    foreground: true,
                    ..Default::default()
                }),
                false,
                true,
            ),
        ] {
            let Ok(Command::Mcp {
                live: parsed,
                legacy: is_legacy,
                direct: is_direct,
                ..
            }) = parse(argv)
            else {
                panic!("{argv:?} did not parse as mcp");
            };
            assert_eq!(
                (parsed, is_legacy, is_direct),
                (live, legacy, direct),
                "{argv:?}"
            );
        }
        for (argv, error) in [
            (
                &["mcp", "--live", "--legacy-mcp"][..],
                "--legacy-mcp is not a live option",
            ),
            (
                &["mcp", "--foreground", "--socket", "/tmp/s"],
                "--socket is unavailable: live mode owns its runtime",
            ),
            (
                &["mcp", "--live", "--text-only"],
                "--text-only is unavailable: live mode returns window images",
            ),
            (
                &["mcp", "--foreground", "--embedded"],
                "--embedded is not a live option",
            ),
            (
                &["--pid", "5"],
                "--pid belongs after the mcp subcommand: cua-driver mcp --pid PID",
            ),
        ] {
            assert_eq!(parse(argv).err().as_deref(), Some(error), "{argv:?}");
        }
    }

    #[test]
    fn verify_running_daemon_grants_is_idempotent_and_fails_closed() {
        use std::collections::BTreeSet;
        let with_grant = || Ok(Some(BTreeSet::from([String::from("existing_profile")])));
        let empty = || Ok(Some(BTreeSet::new()));

        assert!(
            verify_running_daemon_grants("/s", &args(&["existing-profile"]), with_grant).is_ok()
        );
        assert!(verify_running_daemon_grants(
            "/s",
            &args(&["existing_profile", "existing-profile"]),
            with_grant,
        )
        .is_ok());

        let missing = verify_running_daemon_grants("/s", &args(&["existing-profile"]), empty)
            .unwrap_err()
            .to_string();
        assert!(
            missing.contains("missing requested grant(s): existing-profile"),
            "{missing}"
        );
        assert!(missing.contains("cua-driver stop"), "{missing}");
        assert!(missing.contains("--grant existing-profile"), "{missing}");

        let omitted = verify_running_daemon_grants("/s", &args(&["existing-profile"]), || Ok(None))
            .unwrap_err()
            .to_string();
        assert!(omitted.contains("launch_grants"), "{omitted}");

        let unreachable = verify_running_daemon_grants("/s", &args(&["existing-profile"]), || {
            Err(anyhow::anyhow!("timeout"))
        })
        .unwrap_err()
        .to_string();
        assert!(unreachable.contains("could not verify"), "{unreachable}");

        let unknown = verify_running_daemon_grants("/s", &args(&["bogus"]), || {
            panic!("unknown grant should fail before querying daemon")
        })
        .unwrap_err()
        .to_string();
        assert!(unknown.contains("unknown launch grant"), "{unknown}");
    }

    #[cfg(unix)]
    #[test]
    fn ensure_mcp_daemon_accepts_running_daemon_with_matching_grant_and_rejects_missing() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        fn spawn_status_server(
            socket_path: &std::path::Path,
            payload: serde_json::Value,
        ) -> (Arc<AtomicBool>, std::thread::JoinHandle<()>) {
            let listener = UnixListener::bind(socket_path).unwrap();
            listener.set_nonblocking(true).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let stop_flag = stop.clone();
            let handle = std::thread::spawn(move || {
                while !stop_flag.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ =
                                stream.set_read_timeout(Some(std::time::Duration::from_secs(1)));
                            let mut line = String::new();
                            let read = BufReader::new(&stream).read_line(&mut line);
                            if read.is_ok_and(|n| n > 0) {
                                let reply = if line.contains("\"list\"") {
                                    serde_json::json!({"ok": true, "result": []})
                                } else if line.contains("\"authorization_status\"") {
                                    serde_json::json!({"ok": true, "result": payload})
                                } else {
                                    continue;
                                };
                                let _ = writeln!(stream, "{reply}");
                                let _ = stream.flush();
                            }
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });
            (stop, handle)
        }

        let dir = tempfile::tempdir().unwrap();
        let ok_sock = dir.path().join("ok.sock");
        let (stop_ok, handle_ok) = spawn_status_server(
            &ok_sock,
            serde_json::json!({"launch_grants": ["existing_profile"]}),
        );
        assert!(crate::serve::is_daemon_listening(ok_sock.to_str().unwrap()));
        let mut recorded = None;
        let res = ensure_mcp_daemon(
            ok_sock.to_str().unwrap(),
            &args(&["existing-profile"]),
            |startup, success, _| recorded = Some((startup, success)),
        );
        stop_ok.store(true, Ordering::Relaxed);
        let _ = handle_ok.join();
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(recorded, Some((McpDaemonStartup::AlreadyRunning, true)));

        let miss_sock = dir.path().join("miss.sock");
        let (stop_miss, handle_miss) =
            spawn_status_server(&miss_sock, serde_json::json!({"launch_grants": []}));
        assert!(crate::serve::is_daemon_listening(
            miss_sock.to_str().unwrap()
        ));
        let mut recorded = None;
        let err = ensure_mcp_daemon(
            miss_sock.to_str().unwrap(),
            &args(&["existing-profile"]),
            |startup, success, _| recorded = Some((startup, success)),
        )
        .unwrap_err()
        .to_string();
        stop_miss.store(true, Ordering::Relaxed);
        let _ = handle_miss.join();
        assert!(err.contains("existing-profile"), "{err}");
        assert_eq!(recorded, Some((McpDaemonStartup::AlreadyRunning, false)));
    }

    #[test]
    fn ensure_mcp_daemon_rejects_unknown_grant_when_daemon_not_running() {
        let dir = tempfile::tempdir().unwrap();
        let absent = dir.path().join("absent.sock");
        let mut called = false;
        let err = ensure_mcp_daemon(
            absent.to_str().unwrap(),
            &args(&["existing-profile", "bogus-grant"]),
            |_, _, _| called = true,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("unknown launch grant"), "{err}");
        assert!(err.contains("bogus-grant"), "{err}");
        assert!(!called, "invalid grant must fail before daemon startup");
        assert!(!absent.exists());
    }

    #[test]
    fn daemon_launch_preserves_every_grant_and_custom_socket() {
        let grants = args(&["capability:a", "capability:b"]);
        let launch = daemon_process_arguments("/tmp/driver-test.sock", &grants);
        assert!(launch
            .windows(2)
            .any(|pair| pair == ["--grant", "capability:a"]));
        assert!(launch
            .windows(2)
            .any(|pair| pair == ["--grant", "capability:b"]));
        assert!(launch
            .windows(2)
            .any(|pair| pair == ["--socket", "/tmp/driver-test.sock"]));
    }

    /// The daemon must be launched from the exact installed bundle path. `open -a
    /// CuaDriver` lets LaunchServices pick any registered copy named CuaDriver
    /// (an old version in the Trash or a benchmark folder), which then owns the
    /// permission prompts and the System Settings entry.
    #[cfg(target_os = "macos")]
    #[test]
    fn daemon_launch_targets_the_exact_bundle_path_not_the_app_name() {
        let launch = daemon_launch_arguments(
            "/Applications/CuaDriver.app",
            &crate::serve::default_socket_path(),
            &[],
        );
        assert_eq!(
            launch,
            ["-n", "-g", "/Applications/CuaDriver.app", "--args", "serve"]
        );
        assert!(!launch.contains(&"-a".to_owned()));
        assert!(!launch.contains(&"CuaDriver".to_owned()));
    }

    #[test]
    fn active_session_count_fails_closed_on_malformed_or_nonzero_payloads() {
        assert_eq!(
            active_session_count_from_value(&serde_json::json!({"sessions": [], "count": 0}))
                .unwrap(),
            0
        );
        assert_eq!(
            active_session_count_from_value(&serde_json::json!({"sessions": []})).unwrap(),
            0
        );
        assert_eq!(
            active_session_count_from_value(&serde_json::json!({"sessions": [], "count": 2}))
                .unwrap(),
            2
        );
        assert_eq!(
            active_session_count_from_value(&serde_json::json!({
                "sessions": [{"state": "ending"}],
                "count": 0
            }))
            .unwrap(),
            1
        );
        assert!(active_session_count_from_value(&serde_json::json!({"count": 0})).is_err());
        assert!(active_session_count_from_value(&serde_json::json!({"sessions": null})).is_err());
    }

    #[test]
    fn stale_daemon_restart_decision_skips_explicit_socket_without_probing() {
        let decision = evaluate_stale_daemon_restart(
            true,
            false,
            true,
            "0.86.0",
            || panic!("explicit --socket must not probe metadata"),
            || panic!("explicit --socket must not probe sessions"),
            || panic!("explicit --socket must not run restart preflight"),
        );
        match decision {
            StaleDaemonDecision::Skip { reason } => {
                assert!(reason.contains("explicit --socket"), "{reason}");
            }
            other => panic!("expected Skip, got {other:?}"),
        }

        let embedded = evaluate_stale_daemon_restart(
            false,
            true,
            true,
            "0.86.0",
            || panic!("embedded mode must not probe metadata"),
            || panic!("embedded mode must not probe sessions"),
            || panic!("embedded mode must not run restart preflight"),
        );
        assert!(matches!(embedded, StaleDaemonDecision::Skip { .. }));

        let unsupported_os = evaluate_stale_daemon_restart(
            false,
            false,
            false,
            "0.86.0",
            || panic!("non-macos must not probe metadata"),
            || panic!("non-macos must not probe sessions"),
            || panic!("non-macos must not run restart preflight"),
        );
        assert!(matches!(unsupported_os, StaleDaemonDecision::Skip { .. }));
    }

    #[test]
    fn stale_daemon_restart_decision_covers_version_sessions_embedded_and_blockers() {
        let old = || {
            Ok(StaleDaemonInfo {
                driver_version: "0.79.0".to_owned(),
                pid: 4242,
                embedded: false,
            })
        };

        assert_eq!(
            evaluate_stale_daemon_restart(false, false, true, "0.86.0", old, || Ok(0), || None),
            StaleDaemonDecision::Restart {
                previous_version: "0.79.0".to_owned(),
                pid: 4242,
            }
        );

        let same_version = evaluate_stale_daemon_restart(
            false,
            false,
            true,
            "0.86.0",
            || {
                Ok(StaleDaemonInfo {
                    driver_version: "0.86.0".to_owned(),
                    pid: 4242,
                    embedded: false,
                })
            },
            || panic!("same-version daemon should not be queried for sessions"),
            || None,
        );
        assert!(matches!(same_version, StaleDaemonDecision::Skip { .. }));

        let newer_version = evaluate_stale_daemon_restart(
            false,
            false,
            true,
            "0.86.0",
            || {
                Ok(StaleDaemonInfo {
                    driver_version: "0.87.0".to_owned(),
                    pid: 4242,
                    embedded: false,
                })
            },
            || panic!("newer daemon should not be queried for sessions"),
            || None,
        );
        assert!(matches!(newer_version, StaleDaemonDecision::Skip { .. }));

        let embedded_daemon = evaluate_stale_daemon_restart(
            false,
            false,
            true,
            "0.86.0",
            || {
                Ok(StaleDaemonInfo {
                    driver_version: "0.79.0".to_owned(),
                    pid: 4242,
                    embedded: true,
                })
            },
            || panic!("embedded daemon should not be queried for sessions"),
            || None,
        );
        assert!(matches!(embedded_daemon, StaleDaemonDecision::Skip { .. }));

        for bad_pid in [0, 1] {
            let invalid = evaluate_stale_daemon_restart(
                false,
                false,
                true,
                "0.86.0",
                || {
                    Ok(StaleDaemonInfo {
                        driver_version: "0.79.0".to_owned(),
                        pid: bad_pid,
                        embedded: false,
                    })
                },
                || panic!("invalid pid should not be queried for sessions"),
                || None,
            );
            assert!(matches!(invalid, StaleDaemonDecision::Skip { .. }));
        }

        let meta_err = evaluate_stale_daemon_restart(
            false,
            false,
            true,
            "0.86.0",
            || Err(anyhow::anyhow!("timeout")),
            || panic!("metadata failure must fail closed before sessions query"),
            || None,
        );
        assert!(matches!(meta_err, StaleDaemonDecision::Skip { .. }));

        let busy = evaluate_stale_daemon_restart(
            false,
            false,
            true,
            "0.86.0",
            old,
            || Ok(1),
            || panic!("busy daemon must skip before preflight"),
        );
        match busy {
            StaleDaemonDecision::Skip { reason } => {
                assert!(reason.contains("1 active session"), "{reason}");
            }
            other => panic!("expected Skip, got {other:?}"),
        }

        let sessions_err = evaluate_stale_daemon_restart(
            false,
            false,
            true,
            "0.86.0",
            old,
            || Err(anyhow::anyhow!("Unknown method: sessions_list")),
            || panic!("sessions_list failure must fail closed"),
        );
        assert!(matches!(sessions_err, StaleDaemonDecision::Skip { .. }));

        let blocked = evaluate_stale_daemon_restart(
            false,
            false,
            true,
            "0.86.0",
            old,
            || Ok(0),
            || Some("LaunchAgent not loaded".to_owned()),
        );
        match blocked {
            StaleDaemonDecision::Skip { reason } => {
                assert!(reason.contains("LaunchAgent not loaded"), "{reason}");
            }
            other => panic!("expected Skip, got {other:?}"),
        }
    }

    #[test]
    fn resolve_packed_mcp_proxy_retries_once_after_restart_and_falls_back_safely() {
        use crate::live::{Grant, ProxyOutcome};
        use std::cell::Cell;

        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();

        // 1. Immediate packed success: never restarts or falls back.
        let attempts = Cell::new(0);
        rt.block_on(resolve_packed_mcp_proxy(
            Grant::default(),
            "cua-driver",
            "0.86.0",
            |_| {
                attempts.set(attempts.get() + 1);
                async { Ok(ProxyOutcome::Completed) }
            },
            || async { panic!("must not restart when packed proxy succeeds") },
            || async { panic!("must not fall back when packed proxy succeeds") },
        ))
        .unwrap();
        assert_eq!(attempts.get(), 1);

        // 2. Unsupported -> restarted -> retry succeeds (even with non-default live grant).
        let attempts = Cell::new(0);
        let grant = Grant {
            allow_foreground: true,
            ..Default::default()
        };
        rt.block_on(resolve_packed_mcp_proxy(
            grant,
            "cua-driver",
            "0.86.0",
            |g| {
                assert_eq!(g, grant);
                let n = attempts.get();
                attempts.set(n + 1);
                async move {
                    if n == 0 {
                        Ok(ProxyOutcome::Unsupported)
                    } else {
                        Ok(ProxyOutcome::Completed)
                    }
                }
            },
            || async {
                Ok(StaleDaemonRestart::Restarted {
                    previous_version: "0.79.0".to_owned(),
                })
            },
            || async { panic!("must not fall back when retry succeeds") },
        ))
        .unwrap();
        assert_eq!(attempts.get(), 2);

        // 3. Unsupported -> restarted -> still unsupported: retries once, then falls back.
        let attempts = Cell::new(0);
        let legacy_called = Cell::new(false);
        rt.block_on(resolve_packed_mcp_proxy(
            Grant::default(),
            "cua-driver",
            "0.86.0",
            |_| {
                attempts.set(attempts.get() + 1);
                async { Ok(ProxyOutcome::Unsupported) }
            },
            || async {
                Ok(StaleDaemonRestart::Restarted {
                    previous_version: "0.79.0".to_owned(),
                })
            },
            || {
                legacy_called.set(true);
                async { Ok(()) }
            },
        ))
        .unwrap();
        assert_eq!(attempts.get(), 2);
        assert!(legacy_called.get());

        // 4. Non-default live grant refuses silent legacy fallback when restart is skipped.
        let err = rt
            .block_on(resolve_packed_mcp_proxy(
                grant,
                "cua-driver",
                "0.86.0",
                |_| async { Ok(ProxyOutcome::Unsupported) },
                || async {
                    Ok(StaleDaemonRestart::Skipped {
                        reason: "explicit --socket was provided".to_owned(),
                    })
                },
                || async { panic!("must not fall back with non-default live grant") },
            ))
            .unwrap_err()
            .to_string();
        assert!(err.contains("cannot preserve the live grant"), "{err}");

        // 5. Skipped restart with default grant falls back cleanly without a second packed attempt.
        let attempts = Cell::new(0);
        let legacy_called = Cell::new(false);
        rt.block_on(resolve_packed_mcp_proxy(
            Grant::default(),
            "cua-driver",
            "0.86.0",
            |_| {
                attempts.set(attempts.get() + 1);
                async { Ok(ProxyOutcome::Unsupported) }
            },
            || async {
                Ok(StaleDaemonRestart::Skipped {
                    reason: "1 active session".to_owned(),
                })
            },
            || {
                legacy_called.set(true);
                async { Ok(()) }
            },
        ))
        .unwrap();
        assert_eq!(attempts.get(), 1);
        assert!(legacy_called.get());

        // 6. Restart stopped old daemon, replacement start failed: surfaces error without legacy fallback.
        let err = rt
            .block_on(resolve_packed_mcp_proxy(
                Grant::default(),
                "cua-driver",
                "0.86.0",
                |_| async { Ok(ProxyOutcome::Unsupported) },
                || async {
                    Ok(StaleDaemonRestart::RestartStartFailed {
                        previous_version: "0.79.0".to_owned(),
                        error: anyhow::anyhow!("app bundle missing"),
                    })
                },
                || async { panic!("must not fall back when replacement failed to start") },
            ))
            .unwrap_err()
            .to_string();
        assert!(err.contains("failed to start replacement daemon"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn explicit_socket_skips_stale_daemon_restart_without_touching_socket() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixListener;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("explicit.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let requests = Arc::new(AtomicUsize::new(0));
        let req_count = requests.clone();
        let handle = std::thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let mut line = String::new();
                        if BufReader::new(&stream).read_line(&mut line).is_ok() {
                            req_count.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let outcome = try_restart_stale_daemon(sock.to_str().unwrap(), true, false, &[]);
        stop.store(true, Ordering::Relaxed);
        let _ = handle.join();
        assert_eq!(requests.load(Ordering::SeqCst), 0);
        match outcome {
            StaleDaemonRestart::Skipped { reason } => {
                assert!(reason.contains("explicit --socket"), "{reason}");
            }
            other => panic!("expected Skipped, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn stop_stale_daemon_uses_pid_bound_shutdown_and_handles_mismatch_and_legacy_fallback() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        use std::sync::{Arc, Mutex};

        fn spawn_mock(
            socket_path: &std::path::Path,
            handler: impl Fn(&str) -> (serde_json::Value, bool) + Send + 'static,
        ) -> (Arc<Mutex<Vec<String>>>, std::thread::JoinHandle<()>) {
            let listener = UnixListener::bind(socket_path).unwrap();
            let path = socket_path.to_path_buf();
            let seen = Arc::new(Mutex::new(Vec::new()));
            let seen_ref = seen.clone();
            let handle = std::thread::spawn(move || {
                while let Ok((mut stream, _)) = listener.accept() {
                    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(1)));
                    let mut line = String::new();
                    if BufReader::new(&stream)
                        .read_line(&mut line)
                        .is_ok_and(|n| n > 0)
                    {
                        seen_ref.lock().unwrap().push(line.trim().to_owned());
                        let (reply, exit_now) = handler(&line);
                        let _ = writeln!(stream, "{reply}");
                        let _ = stream.flush();
                        if exit_now {
                            drop(stream);
                            drop(listener);
                            let _ = std::fs::remove_file(&path);
                            return;
                        }
                    }
                }
            });
            (seen, handle)
        }

        let dir = tempfile::tempdir().unwrap();

        // Invalid PIDs fail closed before touching any socket.
        assert!(
            stop_stale_daemon("/nonexistent", 0, std::time::Duration::from_millis(50)).is_err()
        );
        assert!(
            stop_stale_daemon("/nonexistent", 1, std::time::Duration::from_millis(50)).is_err()
        );

        // Matching shutdown_if_pid stops the mock daemon cleanly.
        let ok_sock = dir.path().join("ok-stop.sock");
        let (seen, handle) = spawn_mock(&ok_sock, |line| {
            if line.contains("\"shutdown_if_pid\"") && line.contains("4242") {
                (
                    serde_json::json!({"ok": true, "result": {"shutdown": true}}),
                    true,
                )
            } else {
                (
                    serde_json::json!({"ok": false, "error": "unexpected"}),
                    false,
                )
            }
        });
        let outcome = stop_stale_daemon(
            ok_sock.to_str().unwrap(),
            4242,
            std::time::Duration::from_secs(2),
        )
        .unwrap();
        handle.join().unwrap();
        assert_eq!(outcome, StaleDaemonStop::Stopped);
        assert_eq!(seen.lock().unwrap().len(), 1);

        // PID mismatch means another process already replaced the daemon.
        let mismatch_sock = dir.path().join("mismatch.sock");
        let (_seen, handle) = spawn_mock(&mismatch_sock, |_| {
            (
                serde_json::json!({
                    "ok": false,
                    "error": "daemon pid mismatch (expected 4242, found 9999)",
                    "exit_code": 1
                }),
                true,
            )
        });
        let outcome = stop_stale_daemon(
            mismatch_sock.to_str().unwrap(),
            4242,
            std::time::Duration::from_secs(2),
        )
        .unwrap();
        handle.join().unwrap();
        assert_eq!(outcome, StaleDaemonStop::AlreadyReplaced);

        // Pre-shutdown_if_pid daemon: re-verifies metadata pid and falls back to `shutdown`.
        let legacy_sock = dir.path().join("legacy-stop.sock");
        let (seen, handle) = spawn_mock(&legacy_sock, |line| {
            if line.contains("\"shutdown_if_pid\"") {
                (
                    serde_json::json!({
                        "ok": false,
                        "error": "Unknown method: shutdown_if_pid",
                        "exit_code": 65
                    }),
                    false,
                )
            } else if line.contains("\"metadata\"") {
                (
                    serde_json::json!({
                        "ok": true,
                        "result": {
                            "driver_version": "0.10.0",
                            "contract_version": "1",
                            "tools_list_schema_version": "1",
                            "capability_version": "1",
                            "mcp_protocol_version": "2025-06-18",
                            "pid": 4242,
                            "embedded": false
                        }
                    }),
                    false,
                )
            } else if line.contains("\"shutdown\"") {
                (
                    serde_json::json!({"ok": true, "result": {"shutdown": true}}),
                    true,
                )
            } else {
                (
                    serde_json::json!({"ok": false, "error": "unexpected"}),
                    false,
                )
            }
        });
        let outcome = stop_stale_daemon(
            legacy_sock.to_str().unwrap(),
            4242,
            std::time::Duration::from_secs(2),
        )
        .unwrap();
        handle.join().unwrap();
        assert_eq!(outcome, StaleDaemonStop::Stopped);
        let calls = seen.lock().unwrap();
        assert_eq!(calls.len(), 3, "{calls:?}");
        assert!(calls[0].contains("shutdown_if_pid"));
        assert!(calls[1].contains("metadata"));
        assert!(calls[2].contains("\"shutdown\""));
    }

    fn options_error(values: &[&str]) -> Option<String> {
        let argv = args(values);
        check_options(&argv, &positional_args(&argv)).err()
    }

    #[test]
    fn launcher_argv_passes_the_option_check() {
        let accepted: &[&[&str]] = &[
            // EmbeddedCuaDriverHost::serve_args and the Spaces supervisor.
            &[
                "serve",
                "--embedded",
                "--parent-liveness-stdio",
                "--no-permissions-gate",
                "--socket",
                "/s",
                "--host-bundle-id",
                "com.example",
                "--permission-mode",
                "standard",
                "--capability-manifest",
                "/m.yaml",
                "--approve-capability-manifest",
                "--dangerously-bypass-approvals",
                "--no-overlay",
            ],
            &[
                "serve",
                "--no-automation-prompts",
                "--grant",
                "existing-profile",
            ],
            &["serve", "-psn_0_12345"],
            &[
                "mcp",
                "--embedded",
                "--socket",
                "/s",
                "--host-bundle-id",
                "com.example",
            ],
            &["mcp", "--direct", "--no-overlay", "--glide-ms", "200"],
            &["--socket", "/s"],
            &["status", "--socket", "/s", "--pid-file", "/p"],
            &["--pid-file=/p", "status", "--socket=/s"],
            &["stop", "--socket", "/s", "--expected-pid", "42"],
            &["sessions", "--json"],
            &["sessions", "list", "--socket", "/s"],
            &["channel", "--json"],
            &["channel", "set", "nightly", "--json"],
            &[
                "call",
                "click",
                "{}",
                "--socket",
                "/s",
                "--screenshot-out-file",
                "a.png",
            ],
            &["get_window_state", "{}", "--screenshot-out-file", "a.png"],
            &[
                "cursor",
                "motion",
                "--session",
                "demo",
                "--style",
                "magnetic",
                "--glide-ms",
                "0",
            ],
            &["config", "set", "max_image_dimension", "-1"],
            &["mcp", "--direct", "--glide-ms", "-1"],
            &["status", "--socket=-odd"],
            &[
                "skills",
                "install",
                "--from",
                "main",
                "--force",
                "--all-platforms",
            ],
            &["skills", "install", "--from=main"],
            &["skills", "uninstall", "--all"],
            &[
                "recording",
                "render",
                "in",
                "out.mp4",
                "--scale",
                "2",
                "--no-zoom",
                "--fast-forward",
            ],
            &["permissions", "--json"],
            &["permissions", "status", "--json"],
            &[
                "permissions",
                "vnc",
                "click",
                "10",
                "20",
                "--label",
                "CuaDriver: Accessibility",
                "--server",
                "mac.local:5901",
            ],
            &["permissions", "vnc", "shot", "s.png", "--server=mac.local"],
            &["kwin-capture", "on", "--override-portal-deny"],
            &["dump-docs", "--type", "cli", "-p"],
            &["telemetry", "inspect", "cua_driver_cli_completed", "--json"],
            &["update", "--apply", "--json"],
            &[
                "connect",
                "--client",
                "claude",
                "--client",
                "codex",
                "--dry-run",
                "--replace",
                "--json",
            ],
            &["perception", "status", "--json"],
            &[
                "perception",
                "parse",
                "--image",
                "a.png",
                "--capture",
                "c.json",
                "--json",
            ],
            &[
                "cursor-theme",
                "build",
                "a.lottie",
                "--output",
                "t.cua-theme",
            ],
        ];
        for argv in accepted {
            assert_eq!(options_error(argv), None, "{argv:?}");
        }
    }

    #[test]
    fn recording_start_video_flag_reaches_start_recording() {
        let start_args = |values: &[&str]| {
            let argv = args(values);
            let positionals = positional_args(&argv);
            assert_eq!(positionals[..2], ["recording", "start"]);
            recording_subcommand_args("start", &argv, positionals[2..].iter().copied())
        };
        assert_eq!(
            options_error(&["recording", "start", "/tmp/demo", "--video"]),
            None
        );
        let rest = start_args(&[
            "recording",
            "start",
            "--video",
            "/tmp/demo",
            "--socket",
            "/s",
        ]);
        let parsed = parse_recording_start_args(&rest);
        assert_eq!(parsed.output_dir.map(String::as_str), Some("/tmp/demo"));
        assert!(parsed.record_video);
        assert_eq!(
            start_recording_request_args("/tmp/demo", parsed.record_video),
            serde_json::json!({"output_dir": "/tmp/demo", "record_video": true})
        );

        let rest = start_args(&["recording", "start", "/tmp/demo"]);
        assert!(!parse_recording_start_args(&rest).record_video);
        assert_eq!(
            start_recording_request_args("/tmp/demo", false)["record_video"],
            false
        );
    }

    #[test]
    fn recording_start_reports_video_that_did_not_start() {
        let failed = serde_json::json!({
            "content": [{"type": "text", "text": "✅ Recording started -> /tmp/demo\n\n⚠️ Video capture failed (per-turn JSON+screenshot still running):\nffmpeg not found"}],
            "structuredContent": {"enabled": true, "video_active": false, "last_error": "ffmpeg not found"}
        });
        let warning = video_start_warning(&failed, true).expect("warning");
        assert!(warning.contains("Video capture failed"), "{warning}");
        assert!(warning.contains("ffmpeg not found"), "{warning}");
        assert!(!warning.contains("Recording started"), "{warning}");

        let no_text = serde_json::json!({
            "structuredContent": {"video_active": false, "last_error": "x11grab refused"}
        });
        assert!(video_start_warning(&no_text, true)
            .expect("warning")
            .contains("x11grab refused"));

        let active = serde_json::json!({"structuredContent": {"video_active": true}});
        assert_eq!(video_start_warning(&active, true), None);
        // Without --video, video being off is expected.
        assert_eq!(video_start_warning(&failed, false), None);
    }

    #[test]
    fn recording_render_flags_survive_the_global_parser() {
        let argv = args(&[
            "--socket",
            "/s",
            "recording",
            "render",
            "in",
            "--scale",
            "2.5",
            "out.mp4",
            "--fast-forward",
            "--no-zoom",
            "--socket=/t",
        ]);
        let tail = recording_render_args(&argv);
        assert_eq!(
            tail,
            args(&[
                "in",
                "--scale",
                "2.5",
                "out.mp4",
                "--fast-forward",
                "--no-zoom"
            ])
        );
        assert_eq!(
            parse_recording_render_args(&tail),
            RecordingRenderArgs {
                positionals: args(&["in", "out.mp4"]),
                no_zoom: true,
                scale: 2.5,
                fast_forward: true,
            }
        );
        assert_eq!(
            parse_recording_render_args(&args(&["in", "out.mp4", "--scale=3"])),
            RecordingRenderArgs {
                positionals: args(&["in", "out.mp4"]),
                no_zoom: false,
                scale: 3.0,
                fast_forward: false,
            }
        );
    }

    #[test]
    fn an_option_the_command_does_not_take_is_rejected() {
        let rejected: &[(&[&str], &str)] = &[
            (
                &["status", "--sokcet", "/s"],
                "cua-driver status: unknown option '--sokcet'",
            ),
            (
                &["status", "--json"],
                "cua-driver status: unknown option '--json'",
            ),
            (
                &["stop", "--expected-pidd", "1"],
                "cua-driver stop: unknown option '--expected-pidd'",
            ),
            (
                &["serve", "--permision-mode", "bounded"],
                "cua-driver serve: unknown option '--permision-mode'",
            ),
            (
                &["channel", "status", "--bogus"],
                "cua-driver channel status: unknown option '--bogus'",
            ),
            (
                &["skills", "path", "--force"],
                "cua-driver skills path: unknown option '--force'",
            ),
            (
                &["click", "{}", "--sockt", "/s"],
                "cua-driver click: unknown option '--sockt'",
            ),
            (
                &["status", "--socket"],
                "cua-driver status: option '--socket' needs a value",
            ),
            (
                &["stop", "--socket", "/s", "--socket", "--expected-pidd", "1"],
                "cua-driver stop: option '--socket' needs a value",
            ),
            (
                &["stop", "--socket", "/s", "-psn_expected-pidd", "1"],
                "cua-driver stop: unknown option '-psn_expected-pidd'",
            ),
            (
                &["--bogus", "perception", "status"],
                "cua-driver perception: unknown option '--bogus'",
            ),
            (
                &["--json", "perception", "parse"],
                "cua-driver perception: unknown option '--json'",
            ),
            (
                &["serve", "--socket", "--bogus"],
                "cua-driver serve: option '--socket' needs a value",
            ),
            (
                &["sessions", "--json=yes"],
                "cua-driver sessions: unknown option '--json=yes'",
            ),
            (
                &["permissions", "vnc", "shot", "s.png", "--password", "x"],
                "cua-driver permissions vnc shot: unknown option '--password'",
            ),
            (
                &["permissions", "status", "--label", "x"],
                "cua-driver permissions status: unknown option '--label'",
            ),
            (&["--bogus"], "cua-driver mcp: unknown option '--bogus'"),
        ];
        for (argv, message) in rejected {
            let error = options_error(argv);
            assert!(
                error.as_deref().is_some_and(|e| e.starts_with(message)),
                "{argv:?}: {error:?}"
            );
        }
    }

    #[test]
    fn automation_prompt_flag_is_serve_only() {
        assert_eq!(
            serve_only_authorization_flag(&args(&["mcp", "--no-automation-prompts"])),
            Some("--no-automation-prompts")
        );
    }

    #[test]
    fn expected_pid_keeps_stop_as_the_subcommand() {
        let argv = args(&["--expected-pid", "42", "stop"]);
        assert_eq!(positional_args(&argv), vec!["stop"]);
        assert_eq!(parse_expected_stop_pid(&argv, Some("stop")), Some(42));

        let with_socket = args(&["--socket", "/tmp/cua.sock", "--expected-pid", "42", "stop"]);
        assert_eq!(positional_args(&with_socket), vec!["stop"]);
        assert_eq!(
            parse_expected_stop_pid(&with_socket, Some("stop")),
            Some(42)
        );
    }

    #[test]
    fn expected_pid_is_absent_for_an_ordinary_stop() {
        let argv = args(&["stop"]);
        assert_eq!(parse_expected_stop_pid(&argv, Some("stop")), None);
    }

    #[test]
    fn expected_pid_does_not_shadow_other_subcommands() {
        let argv = args(&["--expected-pid", "42", "status"]);
        assert_eq!(positional_args(&argv), vec!["status"]);
    }

    #[test]
    fn pid_file_is_parsed_for_serve_before_or_after_the_subcommand() {
        for argv in [
            args(&["serve", "--pid-file", "/tmp/cua-driver.pid"]),
            args(&["--pid-file=/tmp/cua-driver.pid", "serve"]),
        ] {
            assert_eq!(positional_args(&argv), vec!["serve"]);
            assert_eq!(
                flag_value(&argv, "--pid-file"),
                Some("/tmp/cua-driver.pid".to_owned())
            );
        }
    }

    #[test]
    fn a_finite_command_is_named_without_its_tool_or_arguments() {
        for (argv, name) in [
            (&["call", "click", r#"{"x":1}"#][..], Some("call")),
            (&["--socket", "/tmp/test", "click", "{}"], Some("call")),
            (&["call", "private input"], Some("call")),
            (&["private input"], Some("call")),
            (&["describe", "click"], Some("describe")),
            (&["recording", "start", "/private/path"], Some("recording")),
            (
                &["mcp-config", "--client", "/private/client"],
                Some("mcp_config"),
            ),
            (&["mcp"], None),
            (&["serve"], None),
            (&["live"], None),
            (&["telemetry"], None),
            (&["--help"], None),
            (&["--version"], None),
            (&["call", "click", "--help"], None),
        ] {
            assert_eq!(finite_command(&args(argv)), name, "{argv:?}");
        }
    }

    #[test]
    fn permission_grant_requires_live_capture_probe() {
        let stale = serde_json::json!({
            "accessibility": true,
            "screen_recording": true,
            "screen_recording_capturable": false
        });

        assert!(!permission_grant_is_ready(&stale));
        assert!(permission_grant_needs_direct_capture(&stale));
    }

    #[test]
    fn permission_grant_accepts_all_live_checks() {
        let ready = serde_json::json!({
            "accessibility": true,
            "screen_recording": true,
            "screen_recording_capturable": true,
            "direct_capture_verification": {}
        });

        assert!(permission_grant_is_ready(&ready));
        assert!(!permission_grant_needs_direct_capture(&ready));
    }

    #[test]
    fn permission_grant_rejects_verification_errors_with_stale_evidence() {
        let failed = serde_json::json!({
            "accessibility": true,
            "screen_recording": true,
            "screen_recording_capturable": true,
            "direct_capture_verification": {},
            "direct_capture_verification_error": {
                "code": "direct_capture_verification_store_failed",
                "message": "read-only evidence store"
            }
        });

        assert!(!permission_grant_is_ready(&failed));
    }

    #[test]
    fn permission_grant_missing_live_probe_is_not_ready() {
        let incomplete = serde_json::json!({
            "accessibility": true,
            "screen_recording": true
        });

        assert!(!permission_grant_is_ready(&incomplete));
    }

    #[test]
    fn permission_status_request_is_read_only_and_uses_the_public_tool_route() {
        let status = permission_status_request();
        assert_eq!(status.method, "call");
        assert_eq!(status.name.as_deref(), Some("check_permissions"));
        let args = status.args.expect("status request args");
        assert_eq!(args.get("prompt"), Some(&serde_json::json!(false)));
        assert_eq!(
            args.get("probe_direct_capture"),
            Some(&serde_json::json!(false))
        );
    }

    #[test]
    fn permission_status_preserves_native_fields_without_macos_grants() {
        use serde_json::json;

        for status in [
            json!({
                "uia": true, "post_message": true, "elevated": true,
                "integrity_level": "High", "integrity_level_rid": 12288,
            }),
            json!({
                "uia": true, "post_message": true, "elevated": false,
                "integrity_level": "Unavailable", "integrity_level_rid": null,
            }),
            json!({"x11": false, "wayland": true, "atspi": false, "xsend_event": false}),
        ] {
            let result = json!({"structuredContent": status});
            assert_eq!(daemon_permission_status(&result, true), Some(status));
        }
        assert_eq!(
            daemon_permission_status(&json!({"structuredContent": {}}), true),
            None
        );
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn permission_status_distinguishes_a_missing_reply_from_a_stopped_driver() {
        let (reason, next) = permission_status_unavailable("cua-driver", true);
        assert_eq!(
            reason,
            "Cua Driver is running but didn't report its permissions."
        );
        assert!(next.contains("cua-driver doctor"));
        let (reason, next) = permission_status_unavailable("cua-driver", false);
        assert!(reason.contains("isn't running"));
        assert!(next.contains("cua-driver serve"));
    }

    #[test]
    fn permission_status_trusts_only_cua_drivers_own_answer() {
        let own = serde_json::json!({"source": {"attribution": "driver-daemon"}});
        let terminal = serde_json::json!({"source": {"attribution": "caller"}});
        let host = serde_json::json!({"source": {"attribution": "host"}});
        assert!(answers_for_cua_driver(&own));
        assert!(!answers_for_cua_driver(&terminal));
        assert!(!answers_for_cua_driver(&host));
        // No per-app permissions (not macOS): nothing to misattribute.
        assert!(answers_for_cua_driver(&serde_json::json!({})));
    }

    #[test]
    fn permission_status_text_says_when_direct_capture_was_last_verified() {
        let verified = serde_json::json!({
            "accessibility": true,
            "screen_recording": true,
            "screen_recording_capturable": null,
            "direct_capture_status": "not_checked",
            "direct_capture_verification": {
                "source": "permissions_grant",
                "verified_at": "2026-08-05T09:30:00Z",
                "bundle_id": "com.trycua.driver.local"
            },
            "source": {"attribution": "driver-daemon"},
        });
        let text = permission_status_text(&verified, "cua-driver-local");
        assert!(
            text.contains(
                "Test screenshot:                             ✅ worked on 2026-08-05 \
                 (checked by `cua-driver-local permissions grant`)"
            ),
            "{text}"
        );

        let unverified = serde_json::json!({
            "accessibility": true,
            "screen_recording": true,
            "screen_recording_capturable": null,
            "direct_capture_status": "not_checked",
        });
        let text = permission_status_text(&unverified, "cua-driver-local");
        assert!(text.contains("Test screenshot:                             not checked yet"));
        assert!(text.contains("Next: run `cua-driver-local permissions grant`."));
    }

    #[test]
    fn permission_grant_says_whether_direct_capture_was_verified_before() {
        let earlier = serde_json::json!({
            "direct_capture_verification": {
                "source": "permissions_grant",
                "verified_at": "2026-08-05T09:30:00Z",
                "bundle_id": "com.trycua.driver"
            }
        });
        assert_eq!(
            permission_grant_direct_capture_history(&earlier),
            "A test screenshot had already worked on 2026-08-05, so macOS may not have asked again."
        );
        assert_eq!(
            permission_grant_direct_capture_history(&serde_json::json!({})),
            "This is the first working test screenshot recorded for this Cua Driver."
        );
    }

    #[test]
    fn permission_status_text_is_plain_and_gives_one_next_step() {
        let off = serde_json::json!({
            "accessibility": true,
            "screen_recording": false,
            "source": {"attribution": "driver-daemon"},
        });
        let text = permission_status_text(&off, "cua-driver");
        assert!(text.contains("Accessibility (use your mouse and keyboard): ✅ on"));
        assert!(text.contains("Screen Recording (see your screen):          ❌ off"));
        assert_eq!(text.matches("Next:").count(), 1);
        assert!(text.contains("Next: run `cua-driver permissions grant`."));

        let on = serde_json::json!({
            "accessibility": true,
            "accessibility_scope": "all_apps",
            "screen_recording": true,
            "screen_recording_capturable": true,
        });
        let text = permission_status_text(&on, "cua-driver");
        assert!(!text.contains("Next:"));
        assert!(text.contains("Accessibility (use your mouse and keyboard): ✅ on\n"));
        assert!(text.contains("Test screenshot"));

        let per_app = serde_json::json!({
            "accessibility": true,
            "accessibility_scope": "per_app",
            "screen_recording": true,
            "screen_recording_capturable": true,
            "source": {"attribution": "driver-daemon"},
        });
        let per_app_text = permission_status_text(&per_app, "cua-driver");
        assert!(
            per_app_text.contains(
                "Accessibility (use your mouse and keyboard): ✅ on (selected apps only)"
            ),
            "{per_app_text}"
        );
        assert!(
            per_app_text.contains(
                "Unselected apps are denied, and selected apps set to Ask First still need your approval."
            ),
            "{per_app_text}"
        );
        assert!(!per_app_text.contains("Next:"));

        for text in [
            permission_status_text(&off, "cua-driver"),
            permission_status_text(&on, "cua-driver"),
            per_app_text,
            permission_status_unavailable("cua-driver", false).0,
            permission_status_unavailable("cua-driver", false).1,
        ] {
            for banned in ["TCC", "daemon", "unknown", "CuaDriver ", "AX "] {
                assert!(!text.contains(banned), "{text:?} contains {banned:?}");
            }
        }
    }

    /// #4802: `call` does not start a daemon. Its hint names a start that
    /// keeps Cua Driver's own identity on macOS.
    #[test]
    fn daemon_start_hint_names_a_launch_that_keeps_the_app_identity() {
        #[cfg(unix)]
        {
            let hint = daemon_start_hint("/tmp/a b;$(x)'q.sock");
            assert!(
                hint.ends_with(r#"--socket '/tmp/a b;$(x)'\''q.sock'"#),
                "{hint}"
            );
        }
        let cli = crate::bundle::cli_name();
        let default_hint = daemon_start_hint(&crate::serve::default_socket_path());
        let custom_hint = daemon_start_hint("/tmp/cua-test.sock");
        #[cfg(target_os = "macos")]
        {
            assert_eq!(
                default_hint,
                format!("Start it with: {cli} permissions grant")
            );
            assert_eq!(
                custom_hint,
                format!(
                    "Start it with: open -n -g {} --args serve --socket /tmp/cua-test.sock",
                    crate::bundle::app_bundle_path()
                )
            );
            // Either form names the socket by its absolute path.
            let relative_hint = daemon_start_hint("rel/cua-test.sock");
            let expected = std::env::current_dir().unwrap().join("rel/cua-test.sock");
            assert!(
                relative_hint.contains(&shell_argument(&expected.to_string_lossy())),
                "{relative_hint}"
            );
            let long_hint = daemon_start_hint(&"s".repeat(100));
            assert!(
                long_hint.contains("longer than the 103 bytes")
                    && long_hint.contains("--socket <shorter absolute path>"),
                "{long_hint}"
            );
        }
        #[cfg(not(target_os = "macos"))]
        {
            assert_eq!(default_hint, format!("Start it with: {cli} serve"));
            assert_eq!(
                custom_hint,
                format!("Start it with: {cli} serve --socket /tmp/cua-test.sock")
            );
        }
    }

    /// #4802: a daemon started inside another app's process tree uses that
    /// app's grants, so status names that app and how to switch.
    #[test]
    fn permission_status_text_names_the_app_whose_grants_the_daemon_uses() {
        let started_by_host = serde_json::json!({
            "accessibility": true,
            "screen_recording": false,
            "source": {
                "attribution": "caller",
                "pid": 500,
                "responsible_pid": 42,
                "responsible_bundle_id": "com.example.host",
            },
        });
        let text = permission_status_text(&started_by_host, "cua-driver");
        assert!(
            text.contains("These are the permissions of com.example.host, not the Cua Driver app."),
            "{text}"
        );
        assert!(
            text.contains(
                "Next: turn them on for com.example.host, or run `cua-driver stop` and then \
                 `cua-driver permissions grant` to use Cua Driver's own permissions."
            ),
            "{text}"
        );
        assert_eq!(text.matches("Next:").count(), 1);

        let granted = serde_json::json!({
            "accessibility": true,
            "screen_recording": true,
            "source": {"attribution": "caller", "responsible_executable": "/opt/host/bin/agent"},
        });
        let text = permission_status_text(&granted, "cua-driver");
        assert!(
            text.contains("permissions of /opt/host/bin/agent"),
            "{text}"
        );
        assert!(!text.contains("Next:"), "{text}");

        let embedded = serde_json::json!({
            "accessibility": false,
            "screen_recording": true,
            "source": {"attribution": "host"},
        });
        let text = permission_status_text(&embedded, "cua-driver");
        assert!(
            text.contains("Next: turn them on for the app Cua Driver runs inside."),
            "{text}"
        );
        assert!(!text.contains("permissions grant"), "{text}");
        for banned in ["TCC", "daemon", "unknown", "CuaDriver ", "AX "] {
            assert!(!text.contains(banned), "{text:?} contains {banned:?}");
        }
    }

    // ── Surface 8: manifest shape ───────────────────────────────────────────

    /// The manifest must carry the four documented top-level keys so a
    /// consumer can branch on `schema_version` and read the canonical
    /// MCP invocation without sniffing argv defaults.
    #[test]
    fn manifest_has_documented_top_level_shape() {
        let m = build_manifest();
        let obj = m.as_object().expect("manifest is an object");

        // schema_version — stable string; consumers branch on this.
        assert_eq!(
            obj.get("schema_version").and_then(|v| v.as_str()),
            Some("1")
        );

        // binary_version — must equal CARGO_PKG_VERSION (current build).
        let bv = obj
            .get("binary_version")
            .and_then(|v| v.as_str())
            .expect("binary_version present and a string");
        assert_eq!(bv, env!("CARGO_PKG_VERSION"));

        // Explicit build-time capability claims let integrations decide whether
        // a Linux artifact can safely auto-enable native Wayland.
        let features = obj
            .get("features")
            .and_then(|v| v.as_object())
            .expect("features is an object");
        for key in ["wayland_native", "portal_input", "portal_capture"] {
            assert!(
                features.get(key).and_then(|v| v.as_bool()).is_some(),
                "features.{key} must be a boolean"
            );
        }
        assert_eq!(
            features.get("wayland_native").and_then(|v| v.as_bool()),
            Some(cfg!(target_os = "linux"))
        );
        assert_eq!(
            features.get("portal_input").and_then(|v| v.as_bool()),
            Some(cfg!(all(target_os = "linux", feature = "portal-input")))
        );
        assert_eq!(
            features.get("portal_capture").and_then(|v| v.as_bool()),
            Some(cfg!(all(target_os = "linux", feature = "portal-capture")))
        );

        // mcp_invocation — { command: <bin path>, args: ["mcp", "--legacy-mcp"] }
        let inv = obj
            .get("mcp_invocation")
            .and_then(|v| v.as_object())
            .expect("mcp_invocation is an object");
        assert!(
            inv.get("command").and_then(|v| v.as_str()).is_some(),
            "mcp_invocation.command must be a string"
        );
        let args = inv
            .get("args")
            .and_then(|v| v.as_array())
            .expect("mcp_invocation.args is an array");
        assert_eq!(args.len(), 2);
        assert_eq!(args[0].as_str(), Some("mcp"));
        assert_eq!(args[1].as_str(), Some("--legacy-mcp"));
    }

    #[test]
    fn manifest_never_advertises_linux_portal_features_on_non_linux_targets() {
        // Simulate a non-Linux build with both Cargo features enabled. This
        // runs on every CI host, so the exact cross-target regression is
        // covered even when Windows only compiles the broader test suite.
        assert_eq!(
            manifest_feature_flags(false, true, true),
            (false, false, false)
        );
    }

    /// Every subcommand entry has the same JSON shape — name + description
    /// + args[] — so consumers can render the catalog uniformly without
    ///
    /// per-subcommand branching.
    #[test]
    fn manifest_subcommands_have_uniform_shape() {
        let m = build_manifest();
        let subs = m
            .get("subcommands")
            .and_then(|v| v.as_array())
            .expect("subcommands");
        for entry in subs {
            let obj = entry.as_object().expect("each subcommand is an object");
            assert!(
                obj.get("name").and_then(|v| v.as_str()).is_some(),
                "subcommand missing name: {entry}"
            );
            assert!(
                obj.get("description").and_then(|v| v.as_str()).is_some(),
                "subcommand missing description: {entry}"
            );
            assert!(
                obj.get("args").and_then(|v| v.as_array()).is_some(),
                "subcommand missing args[]: {entry}"
            );
        }
    }
}
