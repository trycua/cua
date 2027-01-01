// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Command-line entry point. [`run`] parses argv, runs a finite command to
//! completion, and hands the two long-lived ones back to `main`.
//!
//! [`args`] is the whole command surface: parsing, `--help` and `dump-docs`
//! all derive from it.

pub mod args;
pub mod config;
pub mod daemon;
mod docs;
mod manifest;
mod mcp_config;
pub mod permissions;
pub mod recording;
pub mod tools;
mod update;
mod vnc;

use args::{Cli, Cmd, KwinCommand, PermissionsCommand, SessionsCommand, TelemetryCommand};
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
        if let Some(hint) = args::serve_only_hint(&error) {
            eprintln!("\n{hint}");
        }
        exit(USAGE_EXIT);
    }
    print!("{error}");
    exit(0)
}

/// Parse `argv` (without the program name), and name the command for
/// telemetry. Neither a tool name nor any argument is part of that name.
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
    let name = match (&cli.command, matches.subcommand_name()) {
        (Some(Cmd::Tool(_)), _) => "call",
        (_, name) => name.unwrap_or("mcp"),
    };
    Ok((cli, name.replace('-', "_")))
}

/// Saved MCP configurations put options before the command
/// (`--socket /s mcp`) or leave `mcp` out (`--legacy-mcp`). Move such options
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
            // Any other first word is a tool name.
            None if path.is_empty() => root.find_subcommand("call").expect("`call` exists"),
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
        Some(Cmd::Mcp(options) | Cmd::Live(options)) => {
            options.export_environment();
            if let Some(warning) = options.foreground_direct_warning(cfg!(target_os = "macos")) {
                eprintln!("{warning}");
            }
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
    let inventory = crate::inspect_tools_without_runtime;
    match command {
        Cmd::Mcp(_) | Cmd::Live(_) | Cmd::Serve(_) => unreachable!("long-lived commands return to main"),
        Cmd::Version => println!("cua-driver {}", env!("CARGO_PKG_VERSION")),
        Cmd::ListTools => tools::list(&inventory()),
        Cmd::Describe { tool } => tools::describe(&inventory(), &tool),
        Cmd::Call(call) => tools::call(call),
        Cmd::Tool(words) => match args::shorthand_call(words) {
            Ok(call) if tools::is_registered(&inventory(), &call.tool) => tools::call(call),
            Ok(call) => usage(format!(
                "error: '{}' is neither a command nor a tool. See `cua-driver --help` and `cua-driver list-tools`.",
                call.tool
            )),
            Err(error) => exit_with(error),
        },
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
        Cmd::Sessions { daemon, command } => {
            let SessionsCommand::List = command.unwrap_or_default();
            crate::serve::run_sessions_list_cmd(&daemon.socket.path(), daemon.json);
        }
        Cmd::Grant { daemon, command } => crate::grant::run_grant_cmd(
            command.unwrap_or_default(),
            &daemon.socket.path(),
            daemon.json,
        ),
        Cmd::Revoke(revoke) => crate::serve::run_revoke_cmd(
            &revoke.daemon.socket.path(),
            revoke.session.as_deref(),
            revoke.all,
            revoke.grant.as_deref(),
            &revoke.browser,
            revoke.daemon.json,
        ),
        Cmd::Permissions { status, command } => {
            match command.unwrap_or(PermissionsCommand::Status(status)) {
                PermissionsCommand::Status(daemon) => {
                    permissions::status(daemon.json, daemon.socket.as_deref())
                }
                PermissionsCommand::Grant => permissions::grant(),
                PermissionsCommand::Vnc { server, command } => vnc::run(server, command),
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
            &inventory(),
            options.dry_run,
            options.replace,
            options.json,
        ),
        Cmd::McpConfig(options) => {
            mcp_config::run(options.name.or(options.client).as_deref(), options.no_skills)
        }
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
        Cmd::Perception { command } => crate::perception_cli::run(command),
        Cmd::DumpDocs { kind, pretty } => {
            let docs = match kind.as_str() {
                "cli" => docs::cli(),
                "mcp" => tools::docs(&inventory()),
                _ => serde_json::json!({ "cli": docs::cli(), "mcp": tools::docs(&inventory()) }),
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
  cua-driver list-tools                           # available tools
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
            "serve --embedded --parent-liveness-stdio --no-permissions-gate --socket /s --host-bundle-id com.example --permission-mode standard --capability-manifest /m.yaml --approve-capability-manifest --dangerously-bypass-approvals --no-overlay",
            "serve --no-automation-prompts --grant existing-profile --idle-hide-ms 0",
            "serve -psn_0_12345",
            "-psn_0_12345",
            "mcp --embedded --socket /s --host-bundle-id com.example",
            "mcp --legacy-mcp --socket /s",
            "mcp --direct --no-overlay --idle-hide-ms 200",
            "status --socket=-odd --pid-file /p",
            "stop --socket /s --expected-pid 42",
            "sessions --json",
            "sessions list --json --socket /s",
            "permissions --json --socket /s",
            "permissions status --json",
            "permissions grant",
            "permissions vnc shot s.png --server mac:5901",
            "permissions vnc --server mac click 10 20 --label=Accessibility",
            "permissions vnc type-env VM_PASSWORD",
            "recording",
            "recording render in out.mp4 --scale 2 --no-zoom --fast-forward",
            "config set max_image_dimension -1",
            "config --socket /s get image.format",
            "grant",
            "grant existing-profile --browser chrome --browser edge --ttl 30m",
            "grant revoke existing-profile --json",
            "revoke --grant existing-profile --browser chrome",
            "perception parse --image a.png --capture c.json --json",
            "kwin-capture on --override-portal-deny",
            "autostart kick",
            // What the UAC relaunch in autostart.rs runs.
            "autostart enable --elevated",
            "telemetry install-event",
            "dump-docs --type cli -p",
            "call click {} --socket /s --screenshot-out-file a.png",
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
            "serve --permision-mode bounded",
            "serve -psn_0_x",
            "sessions --json=yes",
            "stop --expected-pid 0",
            "permissions grant --socket /s",
            "permissions --socket /s grant",
            "permissions vnc",
            "permissions vnc --socket /s",
            "permissions vnc paste x",
            "permissions vnc shot",
            "permissions vnc shot s.png --socket /s",
            "permissions vnc shot s.png --label x",
            // A password belongs in the environment, not in the process list.
            "permissions vnc shot s.png --password x",
            "permissions vnc click 1 2",
            "permissions vnc click 1 2 --label=",
            "permissions vnc click 1 -2 --label x",
            "permissions vnc click 1 65536 --label x",
            "revoke",
            // A misspelled guard must not stop the daemon without its check.
            "stop --expected-pidd 1",
            "revoke --session s --grant existing-profile",
            "revoke --all --grant existing-profile",
            "revoke --session s --browser chrome",
            "revoke --all --session s",
            "revoke --all --browser chrome",
            "grant status --ttl 5m",
            "grant status --browser chrome",
            "grant revoke",
            "grant existing-profile --yes",
            "recording start",
            "perception parse --image a.png --json",
            "autostart",
            "autostart bogus",
            "perception parse --image a.png --capture c.json --json --bogus",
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
            "--permission-mode bounded mcp",
            // `status` never had `--json`.
            "--json status",
            "live",
        ] {
            assert!(parse_line(line).is_err(), "{line}");
        }
    }

    /// Every spelling on the left is in saved MCP configurations and scripts.
    #[test]
    fn options_before_the_command_mean_the_same_as_after_it() {
        for (early, late) in [
            ("--socket /tmp/x mcp", "mcp --socket /tmp/x"),
            ("--socket=/tmp/x mcp", "mcp --socket=/tmp/x"),
            (
                "--embedded --socket /s mcp --legacy-mcp",
                "mcp --embedded --socket /s --legacy-mcp",
            ),
            ("--legacy-mcp", "mcp --legacy-mcp"),
            ("--text-only", "mcp --text-only"),
            ("--socket /tmp/x", "mcp --socket /tmp/x"),
            ("--embedded", "mcp --embedded"),
            ("--direct", "mcp --direct"),
            (
                "--grant existing-profile --direct",
                "mcp --grant existing-profile --direct",
            ),
            ("--json doctor", "doctor --json"),
            ("--socket /s stop", "stop --socket /s"),
            ("--json sessions list", "sessions list --json"),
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
            ("--socket /s click {}", "click --socket /s {}"),
            ("--socket /s call click {}", "call --socket /s click {}"),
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
    fn the_earlier_live_spellings_still_select_a_live_session() {
        let pid = |line: &str| match parse_line(line).map(|(cli, _)| cli.command) {
            Ok(Some(Cmd::Mcp(options) | Cmd::Live(options))) => {
                assert!(options.owns_runtime() || options.pid.is_some(), "{line}");
                options.live().expect("a live session")
            }
            other => panic!("{line}: {other:?}"),
        };
        let locked = Grant {
            pid: Some(5),
            ..Default::default()
        };
        assert_eq!(pid("live --pid 5"), locked);
        assert_eq!(pid("mcp --live --pid 5"), locked);
        let everything = pid("live --pid 5 --foreground --image-format jpeg --image-quality 75");
        assert!(everything.foreground);
        assert_eq!(everything.image.quality, Some(75));
        assert_eq!(pid("mcp --live"), Grant::default());
        for line in [
            "live --foreground",
            "live --pid 5 --socket /s",
            "live --pid 5 --text-only",
            "mcp --live --socket /s",
            "mcp --live --legacy-mcp",
            "mcp --live --text-only",
            "mcp --live --embedded",
        ] {
            assert!(parse_line(line).is_err(), "{line}");
        }
    }

    #[test]
    fn a_finite_command_is_named_without_its_tool_or_arguments() {
        for (line, name) in [
            ("call click {}", "call"),
            ("private_input", "call"),
            ("recording start /private/path", "recording"),
            ("list-tools", "list_tools"),
            ("", "mcp"),
        ] {
            assert_eq!(parse_line(line).unwrap().1, name, "{line}");
        }
    }

    #[test]
    fn mcp_options_choose_the_surface_and_the_runtime() {
        for (line, live, legacy, direct) in [
            ("mcp", None, false, false),
            ("mcp --direct", None, false, true),
            ("mcp --direct --legacy-mcp", None, true, true),
            (
                "mcp --foreground --grant existing-profile",
                Some(Grant {
                    foreground: true,
                    ..Default::default()
                }),
                false,
                true,
            ),
            (
                "mcp --pid 5 --foreground",
                Some(Grant {
                    pid: Some(5),
                    foreground: true,
                    ..Default::default()
                }),
                false,
                true,
            ),
            (
                "mcp --socket=/s --allow-foreground --image-format jpeg --image-quality=75",
                Some(Grant {
                    allow_foreground: true,
                    image: ImageDefaults {
                        format: Some(ImageFormat::Jpeg),
                        quality: Some(75),
                    },
                    ..Default::default()
                }),
                false,
                false,
            ),
        ] {
            let options = mcp(line);
            assert_eq!(options.live(), live, "{line}");
            assert_eq!(options.legacy_mcp, legacy, "{line}");
            assert_eq!(options.owns_runtime(), direct, "{line}");
        }
        assert_eq!(mcp("mcp --socket /s").socket.as_deref(), Some("/s"));
    }

    /// Each of these would silently change what the packed surface authorizes
    /// or returns.
    #[test]
    fn conflicting_mcp_options_are_refused() {
        for line in [
            "mcp --direct --socket /s",
            "mcp --foreground --socket /s",
            "mcp --foreground --embedded",
            "mcp --allow-foreground --legacy-mcp",
            "mcp --image-format jpeg --text-only",
            "mcp --pid 0",
            "mcp --pid 2147483648",
            "mcp --pid 5 --pid 6",
            "mcp --pid 5 --socket /s",
            "mcp --pid 5 --text-only",
            "mcp --pid 5 --legacy-mcp",
            "mcp --pid 5 --embedded",
            "mcp --pid 5 --grant existing-profile",
            "mcp --image-format jpg",
            "mcp --image-quality 0",
            "mcp --image-quality 96",
        ] {
            assert!(parse_line(line).is_err(), "{line}");
        }
    }

    #[test]
    fn approved_launcher_lists_compile_to_the_same_flat_rules_as_json() {
        use cua_driver_core::Decision::{Allow, Ask, Deny};
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("policy");
        let start = |text: &str| {
            std::fs::write(&file, text).unwrap();
            let (cli, _) = parse(vec![
                "serve".into(),
                "--permission-mode".into(),
                "bounded".into(),
                "--capability-manifest".into(),
                file.display().to_string(),
                "--approve-capability-manifest".into(),
            ])
            .unwrap();
            let Some(Cmd::Serve(options)) = cli.command else {
                unreachable!()
            };
            options.launch_policy().map(|(p, grant)| {
                assert!(!grant);
                p.unwrap()
            })
        };
        let lists = "expires_after: 1h\nidle_timeout: 10m\nresources: {desktop: {display: true}}\ndeny: [click]\nask: [hover]\nallow:\n  tools: [click, hover, list_apps]\n";
        for version in [
            "version: 1\nmode: bounded",
            "version: 2\nmode: bounded",
            "version: 3",
        ] {
            let p = start(&format!("{version}\n{lists}")).unwrap();
            assert_eq!((p.ttl, p.idle_timeout), (Some(3600), Some(600)));
            for (tool, decision) in [
                ("click", Deny),
                ("hover", Ask),
                ("list_apps", Allow),
                ("kill_app", Deny),
            ] {
                assert_eq!(p.decision(tool, &serde_json::json!({})), decision);
            }
        }
        for (doc, reason) in [
            (format!("version: 3\n{lists}deny: []"), "duplicate entry"),
            (
                format!("version: 1\n{lists}"),
                "unsupported capability manifest version or mode",
            ),
            (
                format!("version: 3\n{lists}").replace("10m", "2h"),
                "invalid manifest lifetime",
            ),
        ] {
            let e = start(&doc).unwrap_err().to_string();
            assert!(e.contains(reason), "{e}");
        }
        let p = start(
            r#"{"rules":[{"tool":"list_apps","decision":"allow"}],"ttl":12,"idle_timeout":6}"#,
        )
        .unwrap();
        assert_eq!(p.decision("list_apps", &serde_json::json!({})), Allow);
        assert_eq!((p.ttl, p.idle_timeout), (Some(12), Some(6)));
    }

    #[test]
    fn mcp_explains_where_authorization_options_belong() {
        for flag in ["--permission-mode", "--no-automation-prompts"] {
            let error = parse_line(&format!("mcp {flag}")).unwrap_err();
            let hint = args::serve_only_hint(&error).unwrap();
            assert!(hint.contains("cua-driver serve"), "{hint}");
        }
        assert!(args::serve_only_hint(&parse_line("mcp --bogus").unwrap_err()).is_none());
    }

    #[test]
    fn foreground_warns_only_where_it_silently_moves_macos_attribution() {
        let warning = |line: &str, macos| mcp(line).foreground_direct_warning(macos);
        assert!(warning("mcp --foreground", true)
            .unwrap()
            .contains("--allow-foreground"));
        assert_eq!(warning("mcp --foreground", false), None);
        assert_eq!(warning("mcp --foreground --direct", true), None);
        assert_eq!(warning("mcp", true), None);
    }

    #[test]
    fn cursor_options_set_only_what_they_name() {
        let defaults = cursor_overlay::CursorConfig::default();
        assert_eq!(mcp("mcp").cursor.config(), defaults);
        let config = mcp("mcp --no-overlay --cursor-reduced-motion on --idle-hide-ms 0")
            .cursor
            .config();
        assert!(!config.enabled && config.reduced_motion);
        assert_eq!(config.idle_hide_ms, 0.0);
        for ignored in ["-1", "NaN"] {
            let line = format!("mcp --cursor-reduced-motion auto --idle-hide-ms {ignored}");
            assert_eq!(mcp(&line).cursor.config(), defaults, "{ignored}");
        }
    }
}
