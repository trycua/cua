// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Command-line entry point. [`run`] parses argv, runs a finite command to
//! completion, and hands the two long-lived ones back to `main`.
//!
//! [`args`] is the whole command surface: parsing, `--help` and `dump-docs`
//! all derive from it.

pub mod args;
mod call;
mod client;
pub mod config;
pub mod daemon;
mod docs;
mod manifest;
mod mcp_config;
pub mod permissions;
pub mod recording;
mod terminal;
mod update;

use args::{
    AppsCommand, Cli, Cmd, KwinCommand, PermissionsCommand, SessionCommand, TelemetryCommand,
};
use clap::{CommandFactory as _, FromArgMatches as _};
use std::sync::Mutex;

pub use args::{McpOptions, ServeOptions};

/// A command that owns the process until its transport closes.
pub enum Command {
    Mcp(McpOptions),
    Serve(ServeOptions),
}

/// Bad usage: `EX_USAGE`.
const USAGE_EXIT: i32 = 64;

/// The finite command this process runs, until it completes.
static FINITE: Mutex<Option<String>> = Mutex::new(None);

/// Consume the observation once, including when a closed pipe ends a command.
pub fn complete(code: i32) -> bool {
    let command = FINITE.lock().unwrap_or_else(|p| p.into_inner()).take();
    let Some(command) = command else { return false };
    crate::telemetry::record_cli_completed(&command, code);
    true
}

/// Early exits do not unwind the stack or return to main, so they give
/// telemetry in flight, such as a failed update, the same chance to finish.
pub fn exit(code: i32) -> ! {
    complete(code);
    crate::telemetry::flush_pending();
    std::process::exit(code)
}

fn usage(message: impl std::fmt::Display) -> ! {
    eprintln!("{message}");
    exit(USAGE_EXIT)
}

/// Print clap's help, version or usage error, and exit.
fn exit_with(error: clap::Error) -> ! {
    crate::broken_pipe::install();
    if error.use_stderr() {
        eprint!("{error}");
        exit(USAGE_EXIT);
    }
    print!("{error}");
    exit(0)
}

/// Parse `argv` (without the program name), and name the command for
/// telemetry. No argument is part of that name.
fn parse(argv: Vec<String>) -> Result<(Cli, String), clap::Error> {
    let definition = Cli::command();
    let argv = argv
        .into_iter()
        .filter(|arg| !is_serial_number(arg))
        .collect();
    let argv = options_after_command(&definition, argv);
    let matches =
        definition.try_get_matches_from(std::iter::once("cua-driver".into()).chain(argv))?;
    let cli = Cli::from_arg_matches(&matches)?;
    let name = matches.subcommand_name().unwrap_or("mcp");
    Ok((cli, name.replace('-', "_")))
}

/// Saved MCP configurations put options before the command
/// (`--socket /s mcp`) or leave `mcp` out (`--embedded`). Move such options
/// behind the innermost command that takes them, for clap to check there.
fn options_after_command(root: &clap::Command, argv: Vec<String>) -> Vec<String> {
    let mut path: Vec<(String, &clap::Command, Vec<String>)> = Vec::new();
    let mut early = Vec::new();
    let mut words = argv.iter().cloned().peekable();
    while let Some(word) = words.peek().cloned() {
        if word.starts_with('-') {
            let name = word.split('=').next().unwrap_or_default().to_owned();
            let takes_value = match name.as_str() {
                "-h" | "--help" | "-V" | "--version" if path.is_empty() => return vec![word],
                _ => find_option(root, &name),
            };
            let Some(takes_value) = takes_value else {
                return argv;
            };
            let more = usize::from(takes_value && !word.contains('='));
            early.push((name, words.by_ref().take(1 + more).collect::<Vec<_>>()));
            continue;
        }
        let parent = path.last().map_or(root, |(_, command, _)| *command);
        let command = match parent.find_subcommand(&word) {
            Some(command) => command,
            // clap names the unknown command.
            None if path.is_empty() => return argv,
            None => break,
        };
        words.next();
        path.push((word, command, Vec::new()));
        if !command.has_subcommands() {
            break;
        }
    }
    if early.is_empty() {
        return argv;
    }
    if path.is_empty() {
        let mcp = root.find_subcommand("mcp").expect("`mcp` exists");
        path.push(("mcp".into(), mcp, Vec::new()));
    }
    for (name, option) in early {
        let owner = path
            .iter()
            .rposition(|(_, command, _)| own_option(command, &name).is_some())
            .unwrap_or(path.len() - 1);
        path[owner].2.extend(option);
    }
    path.into_iter()
        .flat_map(|(word, _, options)| std::iter::once(word).chain(options))
        .chain(words)
        .collect()
}

/// Whether `command` itself has the option `name`, and if it takes a value.
fn own_option(command: &clap::Command, name: &str) -> Option<bool> {
    let option = command.get_arguments().find(|arg| {
        let long = arg.get_long().map(|long| format!("--{long}"));
        let short = arg.get_short().map(|short| format!("-{short}"));
        long.as_deref() == Some(name) || short.as_deref() == Some(name)
    })?;
    Some(option.get_action().takes_values())
}

/// [`own_option`] of `command` or of any command under it.
fn find_option(command: &clap::Command, name: &str) -> Option<bool> {
    own_option(command, name).or_else(|| {
        command
            .get_subcommands()
            .find_map(|command| find_option(command, name))
    })
}

/// macOS LaunchServices may add a process serial number, `-psn_<high>_<low>`,
/// to an app launch.
fn is_serial_number(arg: &str) -> bool {
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    arg.strip_prefix("-psn_")
        .and_then(|serial| serial.split_once('_'))
        .is_some_and(|(high, low)| digits(high) && digits(low))
}

/// Parse argv and run a finite command, which may exit the process. Returns
/// the command only when it is long-lived.
pub fn run() -> Option<Command> {
    let (cli, name) = parse(std::env::args().skip(1).collect()).unwrap_or_else(|e| exit_with(e));
    let command = match cli.command {
        None => {
            use std::io::IsTerminal as _;
            // Bare `cua-driver` serves MCP on stdin, which looks like a hang
            // in a terminal. Piped stdin is the normal MCP client.
            if std::io::stdin().is_terminal() {
                eprint!("{BARE_INVOCATION_HINT}");
                std::process::exit(0);
            }
            return Some(Command::Mcp(McpOptions::default()));
        }
        Some(Cmd::Mcp(options)) => {
            options.export_environment();
            return Some(Command::Mcp(options));
        }
        Some(Cmd::Serve(options)) => {
            options.export_environment();
            return Some(Command::Serve(options));
        }
        Some(command) => command,
    };
    crate::broken_pipe::install();
    if !matches!(command, Cmd::Telemetry { .. }) {
        *FINITE.lock().unwrap_or_else(|p| p.into_inner()) = Some(name);
    }
    run_finite(command);
    None
}

fn run_finite(command: Cmd) {
    match command {
        Cmd::Mcp(_) | Cmd::Serve(_) => unreachable!("long-lived commands return to main"),
        Cmd::Version => println!("cua-driver {}", env!("CARGO_PKG_VERSION")),
        Cmd::Apps { call, command } => {
            let focus = matches!(
                command,
                Some(
                    AppsCommand::Select { focus: true, .. }
                        | AppsCommand::Launch { focus: true, .. }
                        | AppsCommand::Open { focus: true, .. }
                )
            );
            call::run(
                "apps",
                &call,
                None,
                focus,
                call::apps_args(command.as_ref()),
            );
        }
        Cmd::Computer {
            call,
            picture,
            observe,
            command,
        } => {
            let args = call::computer_args(command.as_ref(), &observe, &picture);
            call::run("computer", &call, Some(&picture), false, args);
        }
        Cmd::Browser {
            call,
            picture,
            page,
            command,
        } => {
            let args = call::browser_args(command.as_ref(), &page, &picture);
            call::run("browser", &call, Some(&picture), false, args);
        }
        Cmd::Stop {
            socket,
            expected_pid,
        } => match expected_pid {
            Some(pid) => crate::stop::run_pid_bound_stop_cmd(&socket.path(), pid),
            None => crate::serve::run_stop_cmd(&socket.path()),
        },
        Cmd::Status { socket, pid_file } => {
            crate::serve::run_status_cmd(&socket.path(), pid_file.as_deref())
        }
        Cmd::Session { daemon, command } => {
            let socket = daemon.socket.path();
            let named = |name: Option<String>| {
                terminal::session(name.as_deref())
                    .unwrap_or_else(|error| usage(format!("error: {error}")))
            };
            match command.unwrap_or_default() {
                SessionCommand::List => crate::serve::run_session_list_cmd(&socket, daemon.json),
                SessionCommand::Start { name } => {
                    crate::serve::run_session_cmd(&socket, "start", &named(name), daemon.json)
                }
                SessionCommand::Stop { name } => {
                    crate::serve::run_session_cmd(&socket, "stop", &named(name), daemon.json)
                }
            }
        }
        Cmd::Permissions { status, command } => {
            match command.unwrap_or(PermissionsCommand::Status(status)) {
                PermissionsCommand::Status(daemon) => {
                    permissions::status(daemon.json, daemon.socket.as_deref())
                }
                PermissionsCommand::Grant => permissions::grant(),
            }
        }
        Cmd::Recording { socket, command } => {
            recording::run(&socket.path(), command.unwrap_or_default())
        }
        Cmd::Config { socket, command } => config::run(&socket.path(), command.unwrap_or_default()),
        Cmd::Telemetry { command } => match command {
            TelemetryCommand::Enable => crate::telemetry::run_set_enabled(true),
            TelemetryCommand::Disable => crate::telemetry::run_set_enabled(false),
            TelemetryCommand::Status { json } => crate::telemetry::run_status(json),
            TelemetryCommand::Inspect { event, json: _ } => {
                println!("{:#}", crate::telemetry::inspect(&event));
            }
            TelemetryCommand::ResetId => crate::telemetry::run_reset_id(),
            TelemetryCommand::InstallEvent => crate::telemetry::capture_install(),
        },
        Cmd::Update { apply, json } => update::update(apply, json),
        Cmd::CheckUpdate { json, no_cache } => update::check(json, no_cache),
        Cmd::Channel { json, command } => update::channel(command.unwrap_or_default(), json),
        Cmd::Connect(options) => crate::connect::run_connect(
            &[options.clients, options.client].concat(),
            &cua_driver_live::tool_list(),
            options.dry_run,
            options.replace,
            options.json,
        ),
        Cmd::McpConfig(options) => mcp_config::run(
            options.name.or(options.client).as_deref(),
            options.no_skills,
        ),
        Cmd::Skills { command } => crate::skills::run(command.unwrap_or_default()),
        Cmd::Manifest { pretty } => print_json(&manifest::build(), pretty),
        Cmd::Doctor(args) | Cmd::Test(args) | Cmd::Diagnose(args) => {
            let report = crate::doctor::run(args.fix);
            if args.json {
                print_json(&report.to_json(), true);
            } else {
                print!("{}", report.to_text());
            }
            if report.has_errors() {
                exit(1);
            }
        }
        Cmd::Autostart { command } => crate::autostart::run_autostart_cmd(command),
        Cmd::KwinCapture { command } => run_kwin_capture_cmd(command.unwrap_or_default()),
        Cmd::DumpDocs { kind, pretty } => {
            let docs = match kind.as_str() {
                "cli" => docs::cli(),
                "mcp" => docs::mcp(),
                _ => serde_json::json!({ "cli": docs::cli(), "mcp": docs::mcp() }),
            };
            print_json(&docs, pretty);
        }
    }
}

/// `cua-driver kwin-capture status|on|off`.
#[cfg(target_os = "linux")]
fn run_kwin_capture_cmd(command: KwinCommand) {
    use platform_linux::wayland::kwin_access::{report, save, Setting};
    let setting = match command {
        KwinCommand::Status => None,
        KwinCommand::On {
            override_portal_deny: false,
        } => Some(Setting::On),
        KwinCommand::On {
            override_portal_deny: true,
        } => Some(Setting::OverridePortalDeny),
        KwinCommand::Off => Some(Setting::Off),
    };
    if let Some(Err(error)) = setting.map(save) {
        eprintln!("kwin-capture: {error:#}");
        exit(1);
    }
    print!("{}", report());
}

#[cfg(not(target_os = "linux"))]
fn run_kwin_capture_cmd(_: KwinCommand) {
    eprintln!("kwin-capture applies to KDE Plasma on Linux only.");
    exit(1);
}

const BARE_INVOCATION_HINT: &str = "\
cua-driver: bare invocation defaults to the MCP server, which reads
JSON-RPC from stdin. From a terminal that looks like a hang.

You probably meant one of:
  cua-driver apps                                 # apps, windows, displays
  cua-driver status                               # check the daemon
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

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::image_defaults::{ImageDefaults, ImageFormat};
    use cua_driver_core::ipc::lanes::LiveGrant as Grant;

    fn parse_line(line: &str) -> Result<(Cli, String), clap::Error> {
        parse(line.split_whitespace().map(str::to_owned).collect())
    }

    fn mcp(line: &str) -> McpOptions {
        match parse_line(line).map(|(cli, _)| cli.command) {
            Ok(Some(Cmd::Mcp(options))) => options,
            other => panic!("{line}: {other:?}"),
        }
    }

    #[test]
    fn the_command_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn launcher_argv_parses() {
        for line in [
            // EmbeddedCuaDriverHost::serve_args and the Spaces supervisor.
            "serve --embedded --parent-liveness-stdio --socket /s --host-bundle-id com.example --no-overlay",
            "serve --pid-file /p --idle-hide-ms 0",
            "serve -psn_0_12345",
            "-psn_0_12345",
            "mcp --embedded --socket /s --host-bundle-id com.example",
            // What Cua Live writes into agent configurations.
            "mcp --live --embedded --socket /s",
            "mcp --direct --no-overlay --idle-hide-ms 200",
            "status --socket=-odd --pid-file /p",
            "stop --socket /s --expected-pid 42",
            "apps --json --session mail --socket /s",
            "apps select desktop --display 2 --json",
            "computer --query a|b --image-only --json",
            "computer click --row 4 --foreground --out a.png",
            "computer --json click --point 1,2",
            "computer desktop --display 2",
            "computer --args -",
            "browser click --selector #go --profile isolated:work",
            "session",
            "session list --json",
            "session start mail",
            "session stop",
            "permissions --json --socket /s",
            "permissions status --json",
            "permissions grant",
            "recording",
            "recording render in out.mp4 --scale 2 --no-zoom --fast-forward",
            "config set max_image_dimension -1",
            "config --socket /s get image.format",
            "kwin-capture on --override-portal-deny",
            "autostart kick",
            // What the UAC relaunch in autostart.rs runs.
            "autostart enable --elevated",
            "telemetry install-event",
            "dump-docs --type cli -p",
            "update --apply --json",
            "check-update --json --no-cache",
            "channel",
            "channel --json",
            "channel show --json",
            "channel status",
            "channel set nightly --json",
            "connect",
            "connect claude codex --dry-run --replace --json",
            "connect --client claude --client codex",
            "mcp-config",
            "mcp-config codex",
            "mcp-config --client codex --no-skills",
            "skills",
            "skills install --from=main --all-platforms --force",
            "skills update --from main --all-platforms",
            "skills update --replace-copies",
            "skills install --migrate-copies",
            "skills uninstall --all",
            "skills path",
            "manifest -p",
            "doctor --fix --json",
            "test --json",
            "diagnose --json",
            "telemetry inspect cua_driver_cli_completed --json",
        ] {
            assert!(parse_line(line).is_ok(), "{line}: {:?}", parse_line(line).err());
        }
    }

    #[test]
    fn a_misplaced_or_misspelled_option_is_refused() {
        for line in [
            "status --sokcet /s",
            "status --socket",
            "serve --pidfile /p",
            "serve -psn_0_x",
            "session --json=yes",
            "stop --expected-pid 0",
            "permissions grant --socket /s",
            "permissions --socket /s grant",
            "session start a b",
            "apps select TextEdit",
            "computer click",
            "computer click --row 1 --name Save",
            "computer click --point 1",
            "computer click --point -1,2",
            "computer type x --replace",
            "computer type x --point 1,2 --replace",
            "computer scroll down",
            "computer scroll sideways --at 1,2",
            "browser click --selector a --point 1,2",
            "browser cdp Page.reload []",
            // A misspelled guard must not stop the daemon without its check.
            "stop --expected-pidd 1",
            "recording start",
            "autostart",
            "autostart bogus",
            "--bogus",
            "update --aply",
            "check-update --apply",
            "channel set",
            "channel set beta",
            "mcp-config codex --client cursor",
            "skills install --from dev",
            "skills update --force",
            "skills bogus",
            "telemetry inspect",
            "telemetry inspect bogus",
            "--bogus mcp",
            "--socket",
            "--json",
            // `status` never had `--json`.
            "--json status",
        ] {
            assert!(parse_line(line).is_err(), "{line}");
        }
    }

    /// The host decides what the driver may do, so nothing here can. None of
    /// these may come back as an accepted flag that does nothing.
    /// Shell words of one line, without expansion. `None` for other programs.
    fn driver_command(line: &str) -> Option<Vec<String>> {
        let (mut words, mut word, mut quote, mut open) = (vec![], String::new(), None, false);
        for c in line.trim().chars() {
            match (quote, c) {
                (Some(q), c) if c == q => quote = None,
                (None, '"' | '\'') => (quote, open) = (Some(c), true),
                (None, '#') if word.is_empty() => break,
                (None, c) if c.is_whitespace() => {
                    if open || !word.is_empty() {
                        words.push(std::mem::take(&mut word));
                        open = false;
                    }
                }
                (_, c) => word.push(c),
            }
        }
        if open || !word.is_empty() {
            words.push(word);
        }
        (words.first()? == "cua-driver").then_some(words)
    }

    #[test]
    fn every_command_in_the_skill_pack_parses() {
        let mut checked = 0;
        for (name, text) in cua_driver_core::mcp_skills::embedded_files() {
            let mut code = false;
            for line in text.lines() {
                if line.starts_with("```") {
                    code = !code;
                    continue;
                }
                let inline = line.split('`').skip(1).step_by(2).filter(|_| !code);
                for command in inline.chain(code.then_some(line)) {
                    // Placeholders such as <path>, [NAME] and {a|b} are prose.
                    let Some(mut words) = driver_command(command) else {
                        continue;
                    };
                    if words.len() < 2 || command.contains(['<', '[', '…']) {
                        continue;
                    }
                    if let Err(error) = parse(words.split_off(1)) {
                        use clap::error::ErrorKind::*;
                        assert!(
                            matches!(error.kind(), DisplayHelp | DisplayVersion)
                                || !code && error.kind() == MissingRequiredArgument,
                            "{name}: {command}\n{error}"
                        );
                    }
                    checked += 1;
                }
            }
        }
        assert!(checked > 60, "only {checked} commands found");
    }

    #[test]
    fn retired_commands_and_flags_are_unknown() {
        for line in [
            "serve --permission-mode standard",
            "serve --dangerously-bypass-approvals",
            "serve --capability-manifest /m.yaml",
            "serve --approve-capability-manifest",
            "serve --grant existing-profile",
            "serve --no-permissions-gate",
            "serve --no-automation-prompts",
            "serve --cursor-reduced-motion on",
            "mcp --legacy-mcp",
            "mcp --grant existing-profile",
            "live --pid 5",
            "grant",
            "revoke --all",
            "permissions vnc",
            "perception status",
            "list-tools",
            "describe click",
            "call click {}",
            "click {}",
            "sessions list",
        ] {
            assert!(parse_line(line).is_err(), "{line}");
        }
        let root = Cli::command();
        let serve = root.find_subcommand("serve").unwrap();
        let mut flags: Vec<_> = serve
            .get_arguments()
            .filter_map(|arg| arg.get_long())
            .collect();
        flags.sort_unstable();
        assert_eq!(
            flags,
            [
                "embedded",
                "host-bundle-id",
                "idle-hide-ms",
                "no-overlay",
                "parent-liveness-stdio",
                "pid-file",
                "require-hook",
                "socket",
            ]
        );
    }

    /// Every spelling on the left is in saved MCP configurations and scripts.
    #[test]
    fn options_before_the_command_mean_the_same_as_after_it() {
        for (early, late) in [
            ("--socket /tmp/x mcp", "mcp --socket /tmp/x"),
            ("--socket=/tmp/x mcp", "mcp --socket=/tmp/x"),
            (
                "--embedded --socket /s mcp --live",
                "mcp --embedded --socket /s --live",
            ),
            ("--text-only", "mcp --text-only"),
            ("--socket /tmp/x", "mcp --socket /tmp/x"),
            ("--embedded", "mcp --embedded"),
            ("--direct", "mcp --direct"),
            ("--json doctor", "doctor --json"),
            ("--socket /s stop", "stop --socket /s"),
            ("--json session list", "session list --json"),
            (
                "--json --socket /s permissions status",
                "permissions status --json --socket /s",
            ),
            ("permissions --json status", "permissions status --json"),
            ("--json telemetry status", "telemetry status --json"),
            ("--json channel set nightly", "channel --json set nightly"),
            (
                "--socket /s config get image.format",
                "config --socket /s get image.format",
            ),
            (
                "--socket /s computer click --row 1",
                "computer click --socket /s --row 1",
            ),
            ("--session a apps", "apps --session a"),
        ] {
            let parsed = |line| {
                let (cli, name) = parse_line(line).unwrap_or_else(|e| panic!("{line}: {e}"));
                (format!("{:?}", cli.command), name)
            };
            assert_eq!(parsed(early), parsed(late), "{early}");
        }
        let help = parse_line("--socket /s --help").unwrap_err();
        assert_eq!(help.kind(), clap::error::ErrorKind::DisplayHelp);
    }

    /// One option name must not take a value in one command and none in
    /// another, or `options_after_command` could not tell where it ends.
    #[test]
    fn an_option_name_means_one_shape_everywhere() {
        fn check(command: &clap::Command, root: &clap::Command) {
            for long in command.get_arguments().filter_map(|arg| arg.get_long()) {
                let name = format!("--{long}");
                assert_eq!(
                    own_option(command, &name),
                    find_option(root, &name),
                    "{name}"
                );
            }
            command
                .get_subcommands()
                .for_each(|child| check(child, root));
        }
        let root = Cli::command();
        check(&root, &root);
    }

    #[test]
    fn a_finite_command_is_named_without_its_arguments() {
        for (line, name) in [
            ("computer click --name private", "computer"),
            ("recording start /private/path", "recording"),
            ("check-update", "check_update"),
            ("", "mcp"),
        ] {
            assert_eq!(parse_line(line).unwrap().1, name, "{line}");
        }
    }

    #[test]
    fn mcp_options_choose_the_grant_and_the_runtime() {
        for (line, grant, direct) in [
            ("mcp", Grant::default(), false),
            ("mcp --live", Grant::default(), false),
            ("mcp --direct", Grant::default(), true),
            (
                "mcp --foreground",
                Grant {
                    foreground: true,
                    ..Default::default()
                },
                false,
            ),
            (
                "mcp --allow-desktop --text-only",
                Grant {
                    desktop: true,
                    text_only: true,
                    ..Default::default()
                },
                false,
            ),
            (
                "mcp --pid 5 --foreground",
                Grant {
                    pid: Some(5),
                    foreground: true,
                    ..Default::default()
                },
                true,
            ),
            (
                "mcp --socket=/s --allow-foreground --image-format jpeg --image-quality=75",
                Grant {
                    allow_foreground: true,
                    image: ImageDefaults {
                        format: Some(ImageFormat::Jpeg),
                        quality: Some(75),
                    },
                    ..Default::default()
                },
                false,
            ),
        ] {
            let options = mcp(line);
            assert_eq!(options.grant(), grant, "{line}");
            assert_eq!(options.owns_runtime(), direct, "{line}");
        }
        assert_eq!(mcp("mcp --socket /s").socket.as_deref(), Some("/s"));
    }

    #[test]
    fn conflicting_mcp_options_are_refused() {
        for line in [
            "mcp --direct --socket /s",
            "mcp --pid 0",
            "mcp --pid 2147483648",
            "mcp --pid 5 --pid 6",
            "mcp --pid 5 --socket /s",
            "mcp --pid 5 --embedded",
            "mcp --pid 5 --allow-desktop",
            "mcp --image-format jpg",
            "mcp --image-quality 0",
            "mcp --image-quality 96",
        ] {
            assert!(parse_line(line).is_err(), "{line}");
        }
    }

    #[test]
    fn cursor_options_set_only_what_they_name() {
        let defaults = cursor_overlay::CursorConfig::default();
        assert_eq!(mcp("mcp").cursor.config(), defaults);
        let config = mcp("mcp --no-overlay --idle-hide-ms 0").cursor.config();
        assert!(!config.enabled);
        assert_eq!(config.idle_hide_ms, 0.0);
        for ignored in ["-1", "NaN"] {
            let line = format!("mcp --idle-hide-ms {ignored}");
            assert_eq!(mcp(&line).cursor.config(), defaults, "{ignored}");
        }
    }
}
