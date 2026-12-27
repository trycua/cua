// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Command-line entry point. [`run`] parses argv, runs a finite command to
//! completion, and hands the two long-lived ones back to `main`.
//!
//! [`surface`] is the single table of commands and options behind parsing,
//! `--help`, `dump-docs` and `manifest`. Cursor-overlay options are also read
//! by `CursorConfig::from_args()`.

pub mod config;
pub mod daemon;
pub mod mcp_config;
pub mod permissions;
pub mod recording;
mod surface;
pub mod tools;
pub mod update;

use crate::grant::GrantSubcommand;
use cua_driver_core::image_defaults::{ImageDefaults, ImageFormat};
use std::sync::Mutex;

/// A command that owns the process until its transport closes.
pub enum Command {
    Mcp(McpOptions),
    Serve(ServeOptions),
}

#[derive(Debug, Default, PartialEq)]
pub struct McpOptions {
    /// An explicit daemon socket or pipe. Without one, Windows and Linux own a
    /// direct runtime while macOS uses the app daemon to keep its TCC grants.
    pub socket: Option<String>,
    /// Own the runtime in this process. On macOS this is an explicit choice of
    /// TCC attribution, and excludes `socket`.
    pub direct: bool,
    /// Launch grants for residual standard-mode boundaries.
    pub grants: Vec<String>,
    /// Never return image content to this MCP client.
    pub text_only: bool,
    /// With a pid, lock the live `computer` tool to one process. Without one,
    /// serve the packed desktop surface with these preferences.
    pub live: Option<crate::live::Grant>,
    /// Always serve the full legacy tool surface.
    pub legacy: bool,
}

/// Trusted daemon start-up inputs.
pub struct ServeOptions {
    pub socket: Option<String>,
    pub pid_file: Option<String>,
    pub permission_mode: Option<String>,
    pub dangerously_bypass_approvals: bool,
    /// Narrow-only tool and resource ceiling; required in bounded mode.
    pub capability_manifest: Option<String>,
    pub approve_capability_manifest: bool,
    /// Skip the macOS OS-permission onboarding, which is unrelated to
    /// `permission_mode`.
    pub no_permissions_gate: bool,
    pub no_automation_prompts: bool,
    pub grants: Vec<String>,
}

/// Flags whose next token is a value (not a subcommand).
/// We skip both the flag and its value when scanning for the subcommand.
const VALUE_FLAGS: &[&str] = &[
    "--cursor-reduced-motion",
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

/// The words after the program name.
pub(crate) struct Argv(Vec<String>);

impl std::ops::Deref for Argv {
    type Target = [String];

    fn deref(&self) -> &[String] {
        &self.0
    }
}

impl Argv {
    fn has(&self, flag: &str) -> bool {
        self.iter().any(|arg| arg == flag)
    }

    /// Every value of `--flag value` or `--flag=value`.
    fn values(&self, flag: &str) -> Vec<String> {
        let mut values = Vec::new();
        let mut args = self.iter();
        while let Some(arg) = args.next() {
            if arg == flag {
                values.extend(args.next().cloned());
            } else if let Some(value) = arg.strip_prefix(flag).and_then(|v| v.strip_prefix('=')) {
                values.push(value.to_owned());
            }
        }
        values
    }

    /// The first value of `flag`.
    fn value(&self, flag: &str) -> Option<String> {
        self.values(flag).into_iter().next()
    }

    /// The words that are neither options nor their values.
    fn positionals(&self) -> Vec<&str> {
        let mut positionals = Vec::new();
        let mut args = self.iter().map(String::as_str);
        while let Some(arg) = args.next() {
            if VALUE_FLAGS.contains(&arg) {
                args.next();
            } else if !arg.starts_with('-') {
                positionals.push(arg);
            }
        }
        positionals
    }

    /// Everything after the first `word`, for commands that parse their own.
    fn after(&self, word: &str) -> &[String] {
        let at = self.iter().position(|arg| arg == word);
        &self[at.map_or(self.len(), |at| at + 1)..]
    }

    fn socket(&self) -> Option<String> {
        self.value("--socket")
    }

    fn socket_or_default(&self) -> String {
        self.socket()
            .unwrap_or_else(crate::serve::default_socket_path)
    }

    fn prints_help(&self) -> bool {
        self.has("--help") || self.has("-h")
    }

    fn prints_version(&self) -> bool {
        self.has("--version") || self.has("-V")
    }

    /// True for a transport (`mcp`, `serve`, or a bare invocation, which runs
    /// MCP) rather than a finite command. Help and version always exit.
    fn is_long_lived(&self) -> bool {
        !self.prints_help()
            && !self.prints_version()
            && (self.first().is_some_and(|arg| arg == "live")
                || matches!(self.positionals().first(), None | Some(&("mcp" | "serve"))))
    }

    /// The finite command as the closed name telemetry counts. Neither the
    /// tool of a `call` nor any argument is looked at.
    fn finite_command(&self) -> Option<String> {
        if self.prints_help() || self.prints_version() {
            return None;
        }
        match *self.positionals().first()? {
            "mcp" | "serve" | "telemetry" | "live" => None,
            word => Some(match surface::find(surface::COMMANDS, word) {
                Some(command) => command.name.replace('-', "_"),
                None => "call".to_owned(),
            }),
        }
    }
}

// Armed before parsing so validation failures and early exits have the same
// completion path as a normal return.
static FINITE: Mutex<Option<String>> = Mutex::new(None);

/// Consume the observation once, including when a closed pipe ends a command.
pub fn complete(code: i32) -> bool {
    let command = FINITE.lock().unwrap_or_else(|p| p.into_inner()).take();
    let Some(command) = command else { return false };
    crate::telemetry::record_cli_completed(&command, code);
    true
}

/// Early exits do not unwind the stack or return to main.
pub fn exit(code: i32) -> ! {
    complete(code);
    std::process::exit(code)
}

/// Report a usage error: `EX_USAGE`.
fn usage(message: impl std::fmt::Display) -> ! {
    eprintln!("{message}");
    exit(64)
}

/// Parse argv and run a finite command, which may exit the process. Returns
/// the command only when it is long-lived.
pub fn run() -> Option<Command> {
    let args = Argv(std::env::args().skip(1).collect());
    if !args.is_long_lived() {
        crate::broken_pipe::install();
    }
    if !crate::telemetry::is_wrapped_cli_child() {
        if let Some(command) = args.finite_command() {
            *FINITE.lock().unwrap_or_else(|p| p.into_inner()) = Some(command);
        }
    }
    match parse_live(&args) {
        None => {}
        Some(Ok(grant)) => {
            return Some(Command::Mcp(McpOptions {
                direct: true,
                live: Some(grant),
                ..Default::default()
            }))
        }
        Some(Err(None)) => {
            println!("{LIVE_USAGE}");
            exit(0);
        }
        Some(Err(Some(error))) => usage(format!("cua-driver mcp --pid: {error}\n{LIVE_USAGE}")),
    }
    if args.prints_version() {
        println!("cua-driver {}", env!("CARGO_PKG_VERSION"));
        exit(0);
    }
    if args.prints_help() {
        print!(
            "{}",
            surface::command_help(&args).unwrap_or_else(surface::top_level_help)
        );
        exit(0);
    }

    // These go through the environment because every consumer reads the core
    // helpers, and child processes inherit the mode.
    if args.has("--embedded") {
        std::env::set_var(cua_driver_core::EMBEDDED_ENV, "1");
    }
    if let Some(id) = args.value("--host-bundle-id") {
        std::env::set_var(cua_driver_core::HOST_BUNDLE_ID_ENV, id);
    }
    // The daemon shuts down on EOF of a dedicated stdin pipe. The core helper
    // also requires embedded mode, so an MCP proxy's stdin is never read here.
    if args.has("--parent-liveness-stdio") {
        std::env::set_var(cua_driver_core::PARENT_LIVENESS_STDIN_ENV, "1");
    }

    let positionals = args.positionals();
    let expected_pid =
        expected_stop_pid(&args, positionals.first().copied()).unwrap_or_else(|error| usage(error));
    if matches!(positionals.first(), None | Some(&"mcp")) {
        refuse_serve_only_flags(&args);
    }
    if let Err(error) = surface::check_options(&args) {
        usage(error);
    }

    let json = args.has("--json");
    let pretty = args.has("--pretty") || args.has("-p");
    let mut words = positionals.into_iter();
    match words.next() {
        None => {
            use std::io::IsTerminal as _;
            // Bare `cua-driver` serves MCP on stdin, which looks like a hang
            // in a terminal. Piped stdin is the normal MCP client.
            if std::io::stdin().is_terminal() {
                eprint!("{BARE_INVOCATION_HINT}");
                exit(0);
            }
            return Some(Command::Mcp(parse_mcp(&args)));
        }
        Some("mcp") => return Some(Command::Mcp(parse_mcp(&args))),
        Some("serve") => {
            return Some(Command::Serve(ServeOptions {
                socket: args.socket(),
                pid_file: args.value("--pid-file"),
                permission_mode: args.value("--permission-mode"),
                dangerously_bypass_approvals: args.has("--dangerously-bypass-approvals"),
                capability_manifest: args.value("--capability-manifest"),
                approve_capability_manifest: args.has("--approve-capability-manifest"),
                no_permissions_gate: args.has("--no-permissions-gate"),
                no_automation_prompts: args.has("--no-automation-prompts"),
                grants: args.values("--grant"),
            }))
        }
        Some("list-tools") => tools::list(&crate::inspect_tools_without_runtime()),
        Some("describe") => tools::describe(
            &crate::inspect_tools_without_runtime(),
            words.next().unwrap_or(""),
        ),
        Some("call") => {
            let tool = words.next().unwrap_or("");
            let json_args = tools::json_argument(words.next(), "call", &format!("call {tool}"));
            tools::call(&args, tool, json_args);
        }
        Some("connect") => crate::connect::run_connect(
            &args.values("--client"),
            &crate::inspect_tools_without_runtime(),
            args.has("--dry-run"),
            args.has("--replace"),
            json,
        ),
        Some("mcp-config") => {
            mcp_config::run(args.value("--client").as_deref(), args.has("--no-skills"))
        }
        Some("stop") => {
            let socket = args.socket_or_default();
            match expected_pid {
                Some(pid) => crate::stop::run_pid_bound_stop_cmd(&socket, pid),
                None => crate::serve::run_stop_cmd(&socket),
            }
        }
        Some("grant") => {
            let grant = parse_grant(&args, words).unwrap_or_else(|error| usage(error));
            crate::grant::run_grant_cmd(grant, &args.socket_or_default(), json);
        }
        Some("revoke") => {
            let (session, grant) = (args.value("--session"), args.values("--grant"));
            let (all, browsers) = (args.has("--all"), args.values("--browser"));
            if let Some(extra) = words.next() {
                usage(format!("Unexpected argument '{extra}' for `revoke`"));
            }
            if grant.len() > 1 {
                usage("revoke accepts at most one --grant <name>");
            }
            if usize::from(all) + usize::from(session.is_some()) + grant.len() != 1 {
                usage("revoke requires exactly one of --session <id>, --grant <name>, or --all");
            }
            if !browsers.is_empty() && grant.is_empty() {
                usage("revoke --browser can only be used together with --grant <name>");
            }
            crate::serve::run_revoke_cmd(
                &args.socket_or_default(),
                session.as_deref(),
                all,
                grant.first().map(String::as_str),
                &browsers,
                json,
            );
        }
        Some("status") => crate::serve::run_status_cmd(
            &args.socket_or_default(),
            args.value("--pid-file").as_deref(),
        ),
        Some("sessions") => match words.next() {
            None | Some("list") => {
                crate::serve::run_sessions_list_cmd(&args.socket_or_default(), json)
            }
            Some(other) => usage(format!(
                "Unknown sessions subcommand '{other}'. Valid: list"
            )),
        },
        Some("recording") => recording::run(&args, words),
        Some("dump-docs") => {
            let kind = args.value("--type");
            tools::dump_docs(
                &crate::inspect_tools_without_runtime(),
                pretty,
                kind.as_deref().unwrap_or("all"),
            );
        }
        Some("manifest") => print_json(&surface::manifest(), pretty),
        Some("update") => update::run(args.has("--apply"), json),
        Some("check-update") => update::check(json, args.has("--no-cache")),
        Some("channel") => match (words.next().unwrap_or("status"), words.next()) {
            ("status", _) => update::channel(None, json),
            ("set", Some(value)) => update::channel(Some(value), json),
            ("set", None) => usage("Usage: cua-driver channel set <stable|nightly>"),
            (other, _) => usage(format!(
                "Unknown channel subcommand '{other}'. Valid: status, set"
            )),
        },
        // `diagnose` and `test` are older names of the same report.
        Some("doctor" | "diagnose" | "test") => {
            // The banner goes to stderr, but `--json` callers want silence.
            if !json {
                crate::version_check::maybe_announce_update();
            }
            let report = crate::doctor::run(args.has("--fix"));
            if json {
                print_json(&report.to_json(), true);
            } else {
                print!("{}", report.to_text());
            }
            if report.has_errors() {
                exit(1);
            }
        }
        Some("permissions") => match words.next().unwrap_or("status") {
            "status" => permissions::status(json, args.socket().as_deref()),
            "grant" => permissions::grant(),
            "vnc" => crate::vnc_cli::run(args.after("vnc")),
            other => usage(format!(
                "unknown permissions subcommand '{other}'. Valid: status, grant, vnc."
            )),
        },
        Some("config") => config::run(&args.socket_or_default(), words),
        Some("telemetry") => match words.next() {
            Some("install-event") => crate::telemetry::capture_install(),
            Some("enable") => crate::telemetry::run_set_enabled(true),
            Some("disable") => crate::telemetry::run_set_enabled(false),
            Some("status") => crate::telemetry::run_status(json),
            Some("reset-id") => crate::telemetry::run_reset_id(),
            Some("inspect") => match words.next() {
                None | Some("") => usage("Usage: cua-driver telemetry inspect <event> --json"),
                Some(event) => crate::telemetry::run_inspect(event),
            },
            _ => usage("Usage: cua-driver telemetry {enable|disable|status [--json]|reset-id|inspect <event> --json}"),
        },
        // Every autostart operation changes the machine, so there is no default.
        Some("autostart") => match words.next() {
            None | Some("") => usage("Usage: cua-driver autostart {enable|disable|status|kick}"),
            Some(subcommand) => crate::autostart::run_autostart_cmd(subcommand),
        },
        Some("kwin-capture") => match words.next().unwrap_or("status") {
            subcommand @ ("status" | "on" | "off") => {
                run_kwin_capture_cmd(subcommand, args.has("--override-portal-deny"))
            }
            _ => usage("Usage: cua-driver kwin-capture {status|on [--override-portal-deny]|off}"),
        },
        Some("skills") => {
            // Read-only by default. Each verb parses its own options.
            let subcommand = words.next().unwrap_or("status");
            let mut flags: Vec<String> = words.map(str::to_owned).collect();
            for arg in args.iter().filter(|arg| arg.starts_with("--")) {
                if !flags.contains(arg) {
                    flags.push(arg.clone());
                }
            }
            crate::skills::run(subcommand, &flags);
        }
        Some("perception") => crate::perception_cli::run(args.after("perception")),
        // Shorthand for `call <tool>`.
        Some(tool) => {
            let json_args = tools::json_argument(words.next(), tool, tool);
            tools::call(&args, tool, json_args);
        }
    }
    None
}

/// `cua-driver kwin-capture status|on|off`.
fn run_kwin_capture_cmd(subcommand: &str, override_portal_deny: bool) {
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

const BARE_INVOCATION_HINT: &str = "\
cua-driver: bare invocation defaults to the MCP server, which reads
JSON-RPC from stdin. From a terminal that looks like a hang.

You probably meant one of:
  cua-driver list-tools                           # available tools
  cua-driver status                               # check the daemon
  cua-driver connect                              # connect your agents
  cua-driver --help                               # everything else

To run the MCP server explicitly (and pipe JSON-RPC by hand):
  cua-driver mcp
";

fn print_json(value: &serde_json::Value, pretty: bool) {
    if pretty {
        println!("{value:#}");
    } else {
        println!("{value}");
    }
}

/// Exit when a daemon-only option was passed to `mcp`: consuming it would
/// leave the default profile active without telling the operator.
fn refuse_serve_only_flags(args: &[String]) {
    let Some(flag) = serve_only_authorization_flag(args) else {
        return;
    };
    eprintln!(
        "cua-driver mcp does not accept {flag}; authorization flags belong to `cua-driver serve`."
    );
    if flag == "--no-automation-prompts" {
        eprintln!("Start `cua-driver serve --no-automation-prompts` before connecting MCP; an auto-started daemon does not enable this protection.");
    }
    eprintln!("For direct MCP authorization, use CUA_DRIVER_PERMISSION_MODE and the related CUA_DRIVER_* environment variables.");
    usage("Otherwise start a configured daemon and connect with `cua-driver mcp --socket <path>`.");
}

fn expected_stop_pid(args: &Argv, command: Option<&str>) -> Result<Option<u32>, &'static str> {
    let Some(raw) = args.value("--expected-pid") else {
        return Ok(None);
    };
    if command != Some("stop") {
        return Err("--expected-pid is valid only with `cua-driver stop`");
    }
    match raw.parse() {
        Ok(pid) if pid != 0 => Ok(Some(pid)),
        _ => Err("--expected-pid requires a positive integer PID"),
    }
}

fn parse_grant<'a>(
    args: &Argv,
    mut words: impl Iterator<Item = &'a str>,
) -> Result<GrantSubcommand, String> {
    let browsers = args.values("--browser");
    let mut ttl = args.values("--ttl");
    if ttl.len() > 1 {
        return Err("grant accepts at most one --ttl <duration>".into());
    }
    let ttl = ttl.pop();
    let name = words.next().unwrap_or("status");
    let grant = match name {
        "status" | "existing-profile" => None,
        "revoke" => Some(
            words
                .next()
                .ok_or("grant revoke requires a grant name (for example: existing-profile)")?,
        ),
        other => {
            return Err(format!(
                "Unknown grant subcommand '{other}'. Valid: existing-profile, status, revoke"
            ))
        }
    };
    if let Some(extra) = words.next() {
        return Err(format!("Unexpected argument '{extra}' for `grant {name}`"));
    }
    match (name, grant) {
        ("status", _) if !browsers.is_empty() || ttl.is_some() => {
            Err("`grant status` does not accept --browser or --ttl".into())
        }
        ("status", _) => Ok(GrantSubcommand::Status),
        (_, Some(_)) if ttl.is_some() => Err("`grant revoke` does not accept --ttl".into()),
        (_, Some(grant)) => Ok(GrantSubcommand::Revoke {
            grant: grant.to_owned(),
            browsers,
        }),
        (_, None) => Ok(GrantSubcommand::ExistingProfile { browsers, ttl }),
    }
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

fn image_options(args: &Argv) -> Result<ImageDefaults, String> {
    let option = |name: &str| {
        let mut values = args.values(name);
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
fn parse_live(args: &Argv) -> Option<Result<crate::live::Grant, Option<String>>> {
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
fn mcp_options(args: &Argv) -> Result<McpOptions, String> {
    // `mcp --pid` always parses as a live grant. Never drop it silently.
    if args.has("--pid") {
        return Err("--pid belongs after the mcp subcommand: cua-driver mcp --pid PID".into());
    }
    let socket = args.socket();
    let foreground = args.has("--foreground");
    // Keep the historical direct runtime for --foreground and --live.
    // Session preferences alone retain the normal daemon path on macOS.
    let direct = args.has("--live") || foreground || args.has("--direct");
    let allow_foreground = args.has("--allow-foreground");
    let image = image_options(args)?;
    let explicit = args.has("--live") || foreground || allow_foreground || !image.is_empty();
    if explicit {
        if socket.is_some() && direct {
            return Err(live_refusal("--socket"));
        }
        if let Some(flag) = ["--legacy-mcp", "--text-only", "--embedded"]
            .into_iter()
            .find(|flag| args.has(flag))
        {
            return Err(live_refusal(flag));
        }
    }
    Ok(McpOptions {
        socket,
        direct,
        grants: args.values("--grant"),
        text_only: args.has("--text-only"),
        live: explicit.then_some(crate::live::Grant {
            pid: None,
            foreground,
            allow_foreground,
            image,
        }),
        legacy: args.has("--legacy-mcp"),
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

fn parse_mcp(args: &Argv) -> McpOptions {
    let options =
        mcp_options(args).unwrap_or_else(|error| usage(format!("cua-driver mcp: {error}")));
    if let Some(warning) = foreground_direct_warning(
        cfg!(target_os = "macos"),
        args.has("--foreground"),
        args.has("--direct"),
        args.has("--live"),
    ) {
        eprintln!("{warning}");
    }
    options
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Argv {
        Argv(values.iter().map(|value| (*value).to_owned()).collect())
    }

    #[test]
    fn only_transports_skip_the_finite_broken_pipe_contract() {
        for transport in [
            &[][..],
            &["mcp"],
            &["serve"],
            &["serve", "--socket", "/tmp/s"],
        ] {
            assert!(args(transport).is_long_lived(), "{transport:?}");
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
            assert!(!args(finite).is_long_lived(), "{finite:?}");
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
            assert!(args(argv).is_long_lived(), "{argv:?}");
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
        let parse = |argv: &[&str]| mcp_options(&args(argv));
        let options = [
            "mcp",
            "--allow-foreground",
            "--image-format",
            "jpeg",
            "--image-quality=75",
        ];
        assert_eq!(options_error(&options), None);
        let McpOptions {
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
        let McpOptions {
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
        let parse = |argv: &[&str]| mcp_options(&args(argv));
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
            let Ok(McpOptions {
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

    fn options_error(values: &[&str]) -> Option<String> {
        surface::check_options(&args(values)).err()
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
            &["mcp", "--direct", "--no-overlay", "--idle-hide-ms", "200"],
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
            &["config", "set", "max_image_dimension", "-1"],
            &["mcp", "--direct", "--idle-hide-ms", "-1"],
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
            &["permissions", "--socket", "/s"],
            &["permissions", "--socket=/s", "--json"],
            &["permissions", "status", "--json"],
            &["permissions", "status", "--socket", "/s"],
            &["--socket", "/s", "permissions", "status", "--json"],
            &["--socket=/s", "permissions"],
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
        ];
        for argv in accepted {
            assert_eq!(options_error(argv), None, "{argv:?}");
        }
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
            (
                &["permissions", "status", "--socket"],
                "cua-driver permissions status: option '--socket' needs a value",
            ),
            (
                &["permissions", "status", "--socket", "--json"],
                "cua-driver permissions status: option '--socket' needs a value",
            ),
            (
                &["permissions", "--socket"],
                "cua-driver permissions: option '--socket' needs a value",
            ),
            (
                &["permissions", "grant", "--socket", "/s"],
                "cua-driver permissions grant: unknown option '--socket'",
            ),
            (
                &["permissions", "--socket", "/s", "grant"],
                "cua-driver permissions grant: unknown option '--socket'",
            ),
            (
                &["permissions", "vnc", "--socket", "/s"],
                "cua-driver permissions vnc: unknown option '--socket'",
            ),
            (
                &["permissions", "vnc", "shot", "s.png", "--socket", "/s"],
                "cua-driver permissions vnc shot: unknown option '--socket'",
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
    fn expected_pid_belongs_to_stop_alone() {
        let parse = |argv: &[&str]| {
            let argv = args(argv);
            let command = argv.positionals().first().copied();
            expected_stop_pid(&argv, command).map_err(str::to_owned)
        };
        assert_eq!(parse(&["stop"]), Ok(None));
        assert_eq!(parse(&["--expected-pid", "42", "stop"]), Ok(Some(42)));
        let with_socket = ["--socket", "/tmp/cua.sock", "--expected-pid", "42", "stop"];
        assert_eq!(parse(&with_socket), Ok(Some(42)));
        assert!(parse(&["stop", "--expected-pid", "0"]).is_err());
        // The value never shadows another command.
        assert!(parse(&["--expected-pid", "42", "status"]).is_err());
    }

    #[test]
    fn a_value_option_reads_the_same_before_or_after_the_command() {
        for argv in [
            ["serve", "--pid-file", "/tmp/cua-driver.pid"].as_slice(),
            &["--pid-file=/tmp/cua-driver.pid", "serve"],
        ] {
            let argv = args(argv);
            assert_eq!(argv.positionals(), ["serve"]);
            assert_eq!(
                argv.value("--pid-file").as_deref(),
                Some("/tmp/cua-driver.pid")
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
            assert_eq!(args(argv).finite_command().as_deref(), name, "{argv:?}");
        }
    }
}
