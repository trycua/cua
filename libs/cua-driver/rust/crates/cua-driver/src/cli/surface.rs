// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The CLI surface as one table: [`COMMANDS`] is what the parser accepts,
//! what `<command> --help` prints, and what `dump-docs` and `manifest` emit.

use super::Argv;
use serde_json::{json, Value};
use std::fmt::Write as _;

/// One command or subcommand. `manifest` keeps its own wording because its
/// consumers read it separately from the reference docs.
#[derive(Clone, Copy)]
pub(super) struct Cmd {
    pub(super) name: &'static str,
    about: &'static str,
    discussion: &'static str,
    args: &'static [Arg],
    opts: &'static [Opt],
    subs: &'static [Cmd],
    default_sub: Option<&'static str>,
    /// `(arguments after "cua-driver ", description)`.
    examples: &'static [(&'static str, &'static str)],
    manifest: (&'static str, &'static [ManifestArg]),
}

/// `(name, type, description)`.
type ManifestArg = (&'static str, &'static str, &'static str);

#[derive(Clone, Copy)]
struct Arg {
    name: &'static str,
    value: &'static str,
    help: &'static str,
    optional: bool,
}

#[derive(Clone, Copy)]
struct Opt {
    name: &'static str,
    short: Option<&'static str>,
    /// The value's type, or `None` for a flag.
    value: Option<&'static str>,
    help: &'static str,
    default: Option<&'static str>,
    required: bool,
    repeatable: bool,
}

const fn cmd(name: &'static str, about: &'static str) -> Cmd {
    Cmd {
        name,
        about,
        discussion: "",
        args: &[],
        opts: &[],
        subs: &[],
        default_sub: None,
        examples: &[],
        manifest: ("", &[]),
    }
}

const fn arg(name: &'static str, value: &'static str, help: &'static str) -> Arg {
    let optional = false;
    Arg {
        name,
        value,
        help,
        optional,
    }
}

const fn optional_arg(name: &'static str, value: &'static str, help: &'static str) -> Arg {
    let optional = true;
    Arg {
        name,
        value,
        help,
        optional,
    }
}

const fn opt(name: &'static str, value: &'static str, help: &'static str) -> Opt {
    let mut opt = flag(name, help);
    opt.value = Some(value);
    opt
}

const fn flag(name: &'static str, help: &'static str) -> Opt {
    Opt {
        name,
        short: None,
        value: None,
        help,
        default: None,
        required: false,
        repeatable: false,
    }
}

/// `const` builder methods: `const fn name(mut self, ..) -> Self`.
macro_rules! builders {
    ($type:ty { $($name:ident($($param:ident: $kind:ty),*) => $field:ident = $value:expr;)* }) => {
        impl $type {
            $(const fn $name(mut self, $($param: $kind),*) -> Self {
                self.$field = $value;
                self
            })*
        }
    };
}

builders!(Cmd {
    discussion(text: &'static str) => discussion = text;
    args(args: &'static [Arg]) => args = args;
    opts(opts: &'static [Opt]) => opts = opts;
    subs(subs: &'static [Cmd]) => subs = subs;
    default_sub(name: &'static str) => default_sub = Some(name);
    examples(examples: &'static [(&'static str, &'static str)]) => examples = examples;
    manifest(about: &'static str, args: &'static [ManifestArg]) => manifest = (about, args);
});

builders!(Opt {
    short(short: &'static str) => short = Some(short);
    default(value: &'static str) => default = Some(value);
    required() => required = true;
    repeatable() => repeatable = true;
});

impl Opt {
    fn label(&self) -> String {
        match self.short {
            Some(short) => format!("-{short}, --{}", self.name),
            None => format!("--{}", self.name),
        }
    }

    fn docs(&self) -> Value {
        let mut docs = json!({
            "name": self.name,
            "short_name": self.short,
            "help": self.help,
            "default_value": self.default,
        });
        match self.value {
            None => docs["default_value"] = json!(false),
            Some(value) => {
                docs["type"] = json!(value);
                docs["is_optional"] = json!(!self.required);
                if self.repeatable {
                    docs["is_repeatable"] = json!(true);
                }
            }
        }
        docs
    }
}

impl Cmd {
    fn split_opts(&self) -> (Vec<&Opt>, Vec<&Opt>) {
        self.opts.iter().partition(|opt| opt.value.is_some())
    }

    fn docs(&self) -> Value {
        let (options, flags) = self.split_opts();
        let mut docs = json!({
            "name": self.name,
            "abstract": self.about,
            "discussion": self.discussion,
            "arguments": self.args.iter().map(|arg| json!({
                "name": arg.name,
                "type": arg.value,
                "help": arg.help,
                "is_optional": arg.optional,
            })).collect::<Value>(),
            "options": options.into_iter().map(Opt::docs).collect::<Value>(),
            "flags": flags.into_iter().map(Opt::docs).collect::<Value>(),
            "subcommands": self.subs.iter().map(Cmd::docs).collect::<Value>(),
            "examples": self.examples.iter().map(|(command, description)| json!({
                "command": format!("cua-driver {command}"),
                "description": description,
            })).collect::<Value>(),
        });
        if let Some(default) = self.default_sub {
            docs["default_subcommand"] = json!(default);
        }
        docs
    }

    /// Terminal help, in the order of the command's generated reference page
    /// (`scripts/docs-generators/lib/cli-mdx.ts`).
    fn help(&self, path: &str) -> String {
        let (options, flags) = self.split_opts();
        let mut usage = path.to_owned();
        if !self.opts.is_empty() {
            usage += " [OPTIONS]";
        }
        for arg in self.args {
            let (open, close) = if arg.optional { ("[", "]") } else { ("", "") };
            let _ = write!(usage, " {open}<{}>{close}", arg.name);
        }
        if !self.subs.is_empty() {
            usage += match self.default_sub {
                Some(_) => " [COMMAND]",
                None => " <COMMAND>",
            };
        }

        let mut out = String::new();
        for prose in [self.about, self.discussion] {
            if !prose.is_empty() {
                let _ = writeln!(out, "{prose}\n");
            }
        }
        let _ = writeln!(out, "Usage: {usage}");
        if let Some(default) = self.default_sub {
            let _ = writeln!(out, "\nWithout a subcommand, runs {path} {default}.");
        }

        let arguments = self
            .args
            .iter()
            .map(|arg| (format!("<{}>", arg.name), arg.help));
        let options = options.into_iter().chain(flags).map(|opt| {
            let mut label = opt.label();
            if let Some(value) = opt.value {
                let repeat = if opt.repeatable { "..." } else { "" };
                let _ = write!(label, " <{}>{repeat}", value.to_lowercase());
            }
            (label, opt.help)
        });
        let commands = self.subs.iter().map(|sub| (sub.name.to_owned(), sub.about));
        for (title, rows) in [
            ("Arguments", arguments.collect::<Vec<_>>()),
            ("Options", options.collect()),
            ("Commands", commands.collect()),
        ] {
            let width = rows.iter().map(|(label, _)| label.len()).max();
            if let Some(width) = width {
                let _ = writeln!(out, "\n{title}:");
                for (label, help) in rows {
                    let _ = writeln!(out, "  {label:width$}  {help}");
                }
            }
        }

        if !self.examples.is_empty() {
            let _ = writeln!(out, "\nExamples:");
        }
        for (command, description) in self.examples {
            let _ = writeln!(out, "  # {description}\n  cua-driver {command}");
        }
        out
    }
}

pub(super) fn find(commands: &'static [Cmd], name: &str) -> Option<&'static Cmd> {
    commands.iter().find(|command| command.name == name)
}

/// The commands `words` names, outermost first. A word that is not a
/// subcommand (an argument value) ends the walk.
fn walk(words: &[&str]) -> Vec<&'static Cmd> {
    let mut commands = COMMANDS;
    let mut path = Vec::new();
    for word in words {
        let Some(command) = find(commands, word) else {
            break;
        };
        path.push(command);
        commands = command.subs;
    }
    path
}

fn names(path: &[&Cmd]) -> String {
    path.iter()
        .map(|command| command.name)
        .collect::<Vec<_>>()
        .join(" ")
}

/// `cua-driver --help`. `help.txt` names every command except `dump-docs`.
pub(super) fn top_level_help() -> String {
    include_str!("help.txt").replacen("{version}", env!("CARGO_PKG_VERSION"), 1)
}

/// `cua-driver <command> [<subcommand>...] --help`, or `None` when the first
/// word is not a command.
pub(super) fn command_help(args: &Argv) -> Option<String> {
    let path = walk(&args.positionals());
    let command = path.last()?;
    Some(command.help(&format!("cua-driver {}", names(&path))))
}

pub(super) fn docs() -> Value {
    json!({
        "name": "cua-driver",
        "version": env!("CARGO_PKG_VERSION"),
        "abstract": "Cross-platform computer-use automation driver.",
        "commands": COMMANDS.iter().map(Cmd::docs).collect::<Value>(),
        "exit_codes": EXIT_CODES.iter()
            .map(|(code, meaning)| json!({ "code": code, "meaning": meaning }))
            .collect::<Value>(),
    })
}

/// The stable, machine-readable description behind `cua-driver manifest`, so
/// downstream hosts need no hardcoded launch argv. `schema_version` changes
/// only when the shape breaks; new fields appear without a bump.
pub(super) fn manifest() -> Value {
    // The runnable path, not a bare name the caller has to resolve.
    let binary = std::env::current_exe()
        .ok()
        .and_then(|path| path.to_str().map(str::to_owned))
        .unwrap_or_else(|| "cua-driver".to_owned());
    let linux = cfg!(target_os = "linux");
    json!({
        "schema_version": "1",
        "binary_version": env!("CARGO_PKG_VERSION"),
        "binary_path": binary,
        // A version cannot prove which optional Linux features this artifact
        // was compiled with; hosts read them here before enabling Wayland.
        "features": {
            "wayland_native": linux,
            "portal_input": linux && cfg!(feature = "portal-input"),
            "portal_capture": linux && cfg!(feature = "portal-capture"),
        },
        // Programmatic wrappers read per-action schemas from `tools/list`, so
        // they get the full registry; `mcp-config` gives LLM clients the
        // packed surface.
        "mcp_invocation": { "command": binary, "args": ["mcp", "--legacy-mcp"] },
        "subcommands": MANIFEST_ORDER
            .iter()
            .filter_map(|name| find(COMMANDS, name))
            .map(|command| {
                let (description, args) = command.manifest;
                json!({
                    "name": command.name,
                    "description": description,
                    "args": args.iter().map(|(name, kind, description)| {
                        json!({ "name": name, "type": kind, "description": description })
                    }).collect::<Value>(),
                })
            })
            .collect::<Value>(),
    })
}

/// Options a command accepts that its table entry does not list.
/// `(command, option, takes_value)`.
const UNLISTED_OPTIONS: &[(&str, &str, bool)] = &[
    // Internal embedded-host lifetime contract (`EmbeddedCuaDriverHost`).
    ("serve", "--parent-liveness-stdio", false),
    // Earlier spelling of the live surface, accepted silently.
    ("mcp", "--live", false),
    // Direct MCP owns a runtime and reads these through `CursorConfig`.
    ("mcp", "--no-overlay", false),
    ("mcp", "--idle-hide-ms", true),
];

/// Reject any option the selected command does not take: its own options,
/// those of the commands above it, and [`UNLISTED_OPTIONS`]. Without this, a
/// misspelled option was skipped and the command ran as if it were absent.
pub(super) fn check_options(args: &Argv) -> Result<(), String> {
    let mut words = args.positionals();
    let first = words.first().copied();
    // `perception` parses the words after its own name, so nothing before it
    // is read by anyone.
    if first == Some("perception") {
        let before = args.iter().position(|arg| arg == "perception");
        let before = &args[..before.unwrap_or(0)];
        return check_against(before, &[], "perception", "perception");
    }
    // Bare `cua-driver` runs MCP, and an unknown first word is a tool name.
    let shown_tool = first.filter(|word| find(COMMANDS, word).is_none());
    match words.first_mut() {
        None => words.push("mcp"),
        Some(word) if shown_tool.is_some() => *word = "call",
        Some(_) => {}
    }
    let mut path = walk(&words);
    let help = names(&path);
    // `channel --json` runs `channel status`, so it takes that one's options.
    if let [only] = path[..] {
        path.extend(only.default_sub.and_then(|name| find(only.subs, name)));
    }

    let unlisted = UNLISTED_OPTIONS
        .iter()
        .filter(|(command, _, _)| *command == path[0].name)
        .map(|(_, option, takes_value)| ((*option).to_owned(), *takes_value));
    let listed = path
        .iter()
        .flat_map(|command| command.opts)
        .flat_map(|opt| {
            let takes_value = opt.value.is_some();
            let short = opt.short.map(|short| (format!("-{short}"), takes_value));
            [(format!("--{}", opt.name), takes_value)]
                .into_iter()
                .chain(short)
        });
    let accepted: Vec<_> = unlisted.chain(listed).collect();
    check_against(args, &accepted, shown_tool.unwrap_or(&help), &help)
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

#[rustfmt::skip]
const SOCKET: Opt = opt("socket", "String", "Override the daemon socket or named-pipe path.");
#[rustfmt::skip]
const JSON: Opt = flag("json", "Emit machine-readable JSON output.");
#[rustfmt::skip]
const JSON_OUTPUT: Opt = flag("json", "Emit machine-readable output.");
#[rustfmt::skip]
const JSON_REPORT: Opt = flag("json", "Emit the probe report as JSON.");
#[rustfmt::skip]
const JSON_CHANNEL: Opt = flag("json", "Emit machine-readable channel state.");
#[rustfmt::skip]
const HOST_BUNDLE_ID: Opt = opt("host-bundle-id", "String", "Advisory host bundle id label echoed in check_permissions output (embedded mode).");
#[rustfmt::skip]
const REDUCED_MOTION: Opt = opt("cursor-reduced-motion", "String", "on moves the agent cursor without gliding; auto and off glide.").default("auto");
#[rustfmt::skip]
const VNC_SERVER: Opt = opt("server", "String", "The Mac's Screen Sharing server, host[:port]. Default $CUA_VNC_SERVER, port 5900.");
#[rustfmt::skip]
const SKILLS_FROM: Opt = opt("from", "String", "Fetch from the main branch instead of the tagged release. Only `main` is accepted; write it as `--from=main`.");
#[rustfmt::skip]
const ALL_PLATFORMS: Opt = flag("all-platforms", "Keep platform-specific skill files for every platform.");
#[rustfmt::skip]
const M_SOCKET: ManifestArg = ("--socket", "string", "Override the daemon socket path.");
#[rustfmt::skip]
const M_JSON_REPORT: ManifestArg = ("--json", "flag", "Machine-readable doctor report.");
#[rustfmt::skip]
const M_JSON: ManifestArg = ("--json", "flag", "Emit machine-readable JSON output.");
#[rustfmt::skip]
const M_HOST_BUNDLE_ID: ManifestArg = ("--host-bundle-id", "string", "Advisory host bundle id label echoed in check_permissions output.");
#[rustfmt::skip]
const M_JSON_CHECK: ManifestArg = ("--json", "flag", "Emit the structured check payload.");

/// Every command, in reference-docs order.
#[rustfmt::skip]
pub(super) const COMMANDS: &[Cmd] = &[
    cmd("mcp", "Run the stdio MCP server.")
        .discussion("Use apps to select a desktop app and computer to observe and act on it. When policy permits, browser attaches to the selected or front browser and returns tabs and page changes. Pass pid or app on browser to select a process in the same call. Use query to search the page, image for a screenshot, or steps to batch page JavaScript, CDP commands, tab changes and waits. For trajectory recording, use cua-driver recording or the individual tools listed by --legacy-mcp. --pid PID serves only computer, locked to that process. On Windows and Linux, bare cua-driver mcp owns the runtime until stdin closes. On macOS it connects to CuaDriver.app to retain the app identity for desktop permissions. Pass --direct for a process-owned runtime and TCC attribution. --legacy-mcp, --socket, --text-only and embedded hosts serve the full registry.")
        .opts(&[
            opt("socket", "String", "Select an explicit daemon socket or named-pipe endpoint."),
            HOST_BUNDLE_ID,
            REDUCED_MOTION,
            opt("grant", "String", "Pre-authorize a residual standard-mode boundary for a newly launched runtime. Repeatable; supported value: existing-profile.").repeatable(),
            opt("image-format", "String", "Default screenshot format for computer and browser (png or jpeg). Overrides image.format for this connection."),
            opt("image-quality", "Number", "Default JPEG quality (1 to 95). Overrides image.quality for this connection."),
            opt("pid", "Number", "Serve only the live computer tool, locked to this process. Owns its runtime on every platform."),
            flag("direct", "Own the runtime in this MCP process; mutually exclusive with --socket."),
            flag("embedded", "Declare embedding-host mode. Without --direct, require the host's private service through --socket instead of auto-launching the standalone app."),
            flag("text-only", "Never send image content to this MCP client: request tools without screenshots and replace any remaining image block with a text note."),
            flag("allow-foreground", "Allow apps focus, browser targeting and DevTools setup to bring windows forward. Computer input stays in the background."),
            flag("foreground", "Allow explicit app focus, foreground input and screen crops. Default delivery is background."),
            flag("legacy-mcp", "List the full registry, including the individual browser tools."),
        ])
        .examples(&[
            ("mcp", "Run the stdio MCP server (what MCP clients launch)"),
            ("mcp --allow-foreground --image-format jpeg --image-quality 75", "Allow window activation and default to JPEG screenshots"),
            ("mcp --socket /tmp/cua-driver.sock", "Connect to a daemon on an explicit socket"),
        ])
        .manifest("Run the MCP stdio server: direct runtime on Windows/Linux, app-daemon proxy on macOS, or explicit service with --socket.", &[
            ("--socket", "string", "Select an explicit daemon socket or named-pipe endpoint."),
            ("--direct", "flag", "Own the runtime in the MCP process; on macOS this explicitly accepts host TCC attribution. Mutually exclusive with --socket."),
            ("--embedded", "flag", "Declare embedding-host mode. Without --direct, requires the host's private service through --socket instead of auto-launching the standalone app."),
            ("--text-only", "flag", "Never send image content to this MCP client: request tools without screenshots and replace any remaining image block with a text note."),
            M_HOST_BUNDLE_ID,
            ("--grant", "repeatable-string", "Pre-authorize a residual standard-mode boundary for a newly launched runtime. Supported value: existing-profile."),
            ("--pid", "string", "Serve only the live computer tool, locked to this process."),
            ("--allow-foreground", "flag", "Allow app focus and browser activation while keeping background input."),
            ("--image-format", "string", "Default packed MCP screenshot format (png or jpeg)."),
            ("--image-quality", "number", "Default packed MCP JPEG quality (1 to 95)."),
            ("--foreground", "flag", "Allow explicit app focus, foreground input and screen crops."),
            ("--legacy-mcp", "flag", "List the full registry, including the individual browser tools."),
        ]),
    cmd("list-tools", "List every registered MCP tool with a one-line description.")
        .examples(&[("list-tools", "List every tool with a one-line description")])
        .manifest("Print the canonical tool name + one-line summary for every registered MCP tool.", &[]),
    cmd("describe", "Print a tool's full description and JSON input schema.")
        .args(&[arg("tool-name", "String", "Name of the MCP tool to describe.")])
        .examples(&[("describe click", "Print a tool's description and input schema")])
        .manifest("Print a single tool's full description + JSON input schema.", &[("tool", "positional-string", "Tool name.")]),
    cmd("call", "Invoke an MCP tool through the running daemon.")
        .discussion("Requires a Cua Driver daemon. JSON arguments may be passed as a positional JSON object or through stdin.")
        .args(&[
            arg("tool-name", "String", "Name of the MCP tool to invoke."),
            optional_arg("json-args", "String", "JSON object for the tool input schema. If omitted, stdin is read when piped."),
        ])
        .opts(&[
            opt("screenshot-out-file", "Path", "Write the first image content block from the response to this path."),
            SOCKET,
            flag("text", "Print the result's text content instead of its structured JSON."),
        ])
        .examples(&[
            ("call list_apps", "Call a tool with no arguments"),
            ("call click '{\"pid\":844,\"x\":100,\"y\":200}'", "Click at window coordinates"),
            ("call get_window_state '{\"pid\":844,\"window_id\":10725}' --screenshot-out-file state.png", "Save the screenshot from a tool response"),
            ("call --text list_windows", "Print a tool's text output instead of its structured JSON"),
            ("call get_window_state '{\"pid\":844,\"window_id\":10725,\"since\":\"s0000002a\"}'", "Read only what changed since an earlier snapshot_id"),
            ("call get_window_state '{\"pid\":844,\"window_id\":10725,\"tree_format\":\"elements\"}'", "Return the structured elements instead of the markdown tree"),
        ])
        .manifest("Invoke a single tool through the required running daemon.", &[
            ("tool", "positional-string", "Tool name."),
            ("json-args", "positional-json", "Tool input JSON (or read from stdin)."),
            ("--screenshot-out-file", "string", "Write image content to this path instead of emitting base64."),
            ("--text", "flag", "Print the result's text content instead of its structured JSON."),
            ("--socket", "string", "Override the required daemon socket path."),
        ]),
    cmd("serve", "Run Cua Driver as a long-running daemon.")
        .discussion("The daemon owns per-process state such as accessibility snapshots, recording state, and cursor overlay state.")
        .opts(&[
            SOCKET,
            opt("pid-file", "Path", "Override the pid-file path."),
            opt("permission-mode", "String", "Immutable agent authorization mode: standard, bounded, or unrestricted.").default("standard"),
            opt("grant", "String", "Pre-authorize a residual standard-mode boundary. Repeatable; supported value: existing-profile.").repeatable(),
            opt("capability-manifest", "Path", "Optional narrow-only tool/resource ceiling; required in bounded mode."),
            HOST_BUNDLE_ID,
            REDUCED_MOTION,
            opt("idle-hide-ms", "Number", "Override how long an idle agent cursor stays visible, in milliseconds."),
            flag("dangerously-bypass-approvals", "Select unrestricted mode and acknowledge its risk."),
            flag("approve-capability-manifest", "Trusted-launcher confirmation that the exact capability manifest was reviewed."),
            flag("no-permissions-gate", "Skip the macOS first-launch permissions gate."),
            flag("no-automation-prompts", "Refuse scripting actions without granted macOS Automation consent."),
            flag("embedded", "Run embedded inside a host app: inherit the host's TCC grants, never prompt or relaunch. Also CUA_DRIVER_EMBEDDED=1."),
            flag("no-overlay", "Disable the agent cursor overlay for this daemon."),
        ])
        .examples(&[
            ("serve", "Run the daemon in the foreground"),
            ("serve --permission-mode bounded --capability-manifest manifest.yaml --approve-capability-manifest", "Start a bounded daemon with a reviewed capability manifest"),
            ("serve --no-overlay", "Run without the agent cursor overlay"),
        ])
        .manifest("Run the long-lived daemon — backs the proxy/auto-relaunch path on macOS and the autostart Session 1+ daemon on Windows.", &[
            ("--socket", "string", "Override the listen socket path."),
            ("--permission-mode", "string", "Immutable daemon authorization mode: standard, bounded, or unrestricted."),
            ("--grant", "repeatable-string", "Pre-authorize a residual standard-mode boundary. Supported value: existing-profile."),
            ("--dangerously-bypass-approvals", "flag", "Select unrestricted mode and acknowledge its risk."),
            ("--capability-manifest", "string", "Optional narrow-only tool/resource ceiling; required in bounded mode."),
            ("--approve-capability-manifest", "flag", "Trusted-launcher confirmation that the exact capability manifest was reviewed."),
            ("--no-permissions-gate", "flag", "Skip the macOS TCC first-launch gate."),
            ("--no-automation-prompts", "flag", "Refuse scripting actions without granted macOS Automation consent."),
            ("--embedded", "flag", "Run embedded inside a host app: inherit the host's TCC grants, never prompt or relaunch. Also CUA_DRIVER_EMBEDDED=1."),
            M_HOST_BUNDLE_ID,
        ]),
    cmd("stop", "Ask the running daemon to exit gracefully.")
        .opts(&[
            SOCKET,
            opt("expected-pid", "Number", "Stop only if the daemon's process id is this one (a positive integer)."),
        ])
        .examples(&[("stop", "Ask the running daemon to exit")])
        .manifest("Stop a running daemon by sending it a shutdown request.", &[M_SOCKET]),
    cmd("grant", "Manage live, in-memory runtime grants on a running daemon without restarting.")
        .discussion("Grants are kept only in daemon memory (never written to disk) and apply only in standard permission mode. Granting requires an interactive terminal and daemon-enforced human confirmation (macOS LocalAuthentication or a single-use terminal code). Revocation is deny-only and works without a terminal.")
        .opts(&[SOCKET, JSON])
        .default_sub("status")
        .examples(&[("grant", "Show active startup and live grants on the running daemon")])
        .manifest("Manage live, in-memory runtime grants on a running daemon without restarting.", &[
            ("subcommand", "positional-string", "existing-profile | status | revoke. Default: status."),
            ("--browser", "repeatable-string", "Scope or revoke specific Chromium browsers (chrome, chromium, edge, brave, arc, helium, vivaldi, opera, dia, or all when granting)."),
            ("--ttl", "string", "Optional expiry duration (1s to 24h, for example 30m or 2h) for existing-profile."),
            M_JSON,
            M_SOCKET,
        ])
        .subs(&[
            cmd("existing-profile", "Grant attachment to existing logged-in Chromium browser profiles without restarting the daemon.")
                .discussion("Requires an interactive terminal (stdin and stderr must be a TTY) and daemon-enforced confirmation. Optional capability manifests still narrow what an agent can access.")
                .opts(&[
                    opt("browser", "String", "Chromium browser to grant (chrome, chromium, edge, brave, arc, helium, vivaldi, opera, dia, or all). Repeat for several.").repeatable(),
                    opt("ttl", "String", "Optional expiry duration between 1s and 24h (for example 30m or 2h). Omit to keep until daemon exit or revoke."),
                    SOCKET,
                    JSON,
                ])
                .examples(&[
                    ("grant existing-profile --browser chrome --ttl 30m", "Interactively grant existing-profile attachment for Chrome for 30 minutes"),
                    ("grant existing-profile", "Interactively grant existing-profile attachment for all Chromium browsers until exit or revoke"),
                ]),
            cmd("status", "Show active startup and live grants on the running daemon. The default subcommand.")
                .opts(&[SOCKET, JSON])
                .examples(&[("grant status --json", "Show active startup and live grants as JSON")]),
            cmd("revoke", "Immediately revoke an active grant (and close grant-backed browser connections).")
                .discussion("Deny-only, unprompted, and works without a terminal. To revoke one browser when an 'all' grant is active, revoke the whole grant first and re-grant specific browsers.")
                .args(&[arg("grant", "String", "Grant name to revoke (for example existing-profile).")])
                .opts(&[
                    opt("browser", "String", "Revoke only this Chromium browser from a scoped grant. Repeat for several.").repeatable(),
                    SOCKET,
                    JSON,
                ])
                .examples(&[
                    ("grant revoke existing-profile", "Immediately revoke the active existing-profile grant"),
                    ("grant revoke existing-profile --browser chrome", "Revoke Chrome from a scoped existing-profile grant"),
                ]),
        ]),
    cmd("revoke", "Revoke one session, one active grant, or every live authorization scope.")
        .discussion("Revocation is deny-only, works without a terminal, and never accepts an approval token. Pass exactly one of --session, --grant, or --all.")
        .opts(&[
            opt("session", "String", "Exact session id to stop and revoke."),
            opt("grant", "String", "Active grant name to revoke (for example existing-profile)."),
            opt("browser", "String", "With --grant, revoke only this Chromium browser from a scoped grant. Repeat for several.").repeatable(),
            SOCKET,
            flag("all", "Stop and revoke every live session and active grant."),
            JSON,
        ])
        .examples(&[
            ("revoke --session 3f9c2a", "Stop and revoke one session"),
            ("revoke --grant existing-profile", "Immediately revoke the active existing-profile grant"),
            ("revoke --all", "Stop and revoke every live session and active grant"),
        ])
        .manifest("Revoke one session, one active grant, or every live authorization scope without minting new authority.", &[
            ("--session", "string", "Exact session id to stop and revoke."),
            ("--grant", "string", "Active grant name to revoke (for example existing-profile)."),
            ("--browser", "repeatable-string", "With --grant, revoke only specific Chromium browser(s)."),
            ("--all", "flag", "Stop and revoke every live session and active grant."),
            M_JSON,
            M_SOCKET,
        ]),
    cmd("status", "Report whether a Cua Driver daemon is running.")
        .opts(&[SOCKET, opt("pid-file", "Path", "Override the pid-file path.")])
        .examples(&[("status", "Check whether the daemon is running")])
        .manifest("Report daemon status (running / not / unhealthy).", &[M_SOCKET]),
    cmd("sessions", "List content-free lifecycle summaries for sessions owned by the daemon runtime.")
        .opts(&[SOCKET, flag("json", "Emit the machine-readable session summary.")])
        .default_sub("list")
        .examples(&[("sessions --json", "List live sessions as JSON")])
        .manifest("List content-free lifecycle summaries for sessions owned by the daemon runtime.", &[
            ("subcommand", "positional-string", "Only: list. Default: list."),
            ("--json", "flag", "Emit the machine-readable session summary."),
            M_SOCKET,
        ])
        .subs(&[
            cmd("list", "List live sessions. The default subcommand.").examples(&[("sessions list", "List live sessions")]),
        ]),
    cmd("permissions", "Inspect or raise macOS TCC permission grants (macOS only).")
        .discussion("macOS only: Accessibility and Screen Recording are macOS TCC grants. See the macOS permissions reference.")
        .default_sub("status")
        .examples(&[("permissions", "Report Accessibility and Screen Recording status")])
        .manifest("Inspect / raise TCC permission grants (macOS).", &[
            ("subcommand", "positional-string", "status | grant | vnc shot <out.png> | vnc click <x> <y> --label <text> | vnc type-env <NAME>"),
            ("--json", "flag", "Machine-readable payload."),
            ("--socket", "string", "status: override the daemon socket path."),
            ("--server", "string", "vnc: the Mac's Screen Sharing server, host[:port]. Default $CUA_VNC_SERVER."),
            ("--label", "string", "vnc click: what the click approves, written to the approval log."),
        ])
        .subs(&[
            cmd("status", "Show whether Cua Driver can use your mouse and keyboard (Accessibility) and see your screen (Screen Recording), read-only and without prompts. The default subcommand.")
                .opts(&[SOCKET, JSON_OUTPUT])
                .examples(&[("permissions status --json", "Report the grants as JSON")]),
            cmd("grant", "Walk through the Accessibility and Screen Recording switches one at a time, then confirm with a test screenshot.")
                .examples(&[("permissions grant", "Request the grants for CuaDriver.app")]),
            cmd("vnc", "Approve the permission prompts through the Mac's Screen Sharing (VNC) server, for a Mac nobody is sitting at.")
                .discussion("Screen Sharing input does not depend on Cua Driver's own permissions, so this works before they are granted, from this Mac or another computer. Run `permissions grant` on the Mac to raise the prompts, approve each one from screenshots, then check with `permissions status`; once both are on, Cua Driver works natively. Credentials come only from the environment: CUA_VNC_USER and CUA_VNC_PASSWORD for a macOS account (Apple Remote Desktop authentication), or CUA_VNC_PASSWORD alone for a VNC password. Clicks and typing are logged to $CUA_VNC_LOG, default ~/.cache/cua-driver/vnc-approvals.log. Only with the owner's authorization; see the macOS permissions reference.")
                .examples(&[("permissions vnc shot screen.png", "Save the screen of $CUA_VNC_SERVER")])
                .subs(&[
                    cmd("shot", "Save a PNG of the whole screen, readable only by you.")
                        .args(&[arg("out", "Path", "PNG path to write.")])
                        .opts(&[VNC_SERVER])
                        .examples(&[("permissions vnc shot screen.png --server mac.local", "Save the remote Mac's screen")]),
                    cmd("click", "Click at a pixel of the screenshot and log what the click approves.")
                        .args(&[
                            arg("x", "Number", "Pixel column in the screenshot."),
                            arg("y", "Number", "Pixel row in the screenshot."),
                        ])
                        .opts(&[
                            VNC_SERVER,
                            opt("label", "String", "What the click approves, such as 'CuaDriver: Accessibility'. Required.").required(),
                        ])
                        .examples(&[("permissions vnc click 640 412 --label \"CuaDriver: Accessibility\"", "Turn on a switch and log it")]),
                    cmd("type-env", "Type the value of an environment variable, then press Return. The value is never printed or logged.")
                        .args(&[arg("name", "String", "Environment variable that holds the text.")])
                        .opts(&[VNC_SERVER])
                        .examples(&[("permissions vnc type-env VM_PASSWORD", "Type a password the owner gave you")]),
                ]),
        ]),
    cmd("connect", "Connect Claude Code, Codex, Cursor and Factory Droid to Cua Driver: add it to each agent that is installed and install the skill pack.")
        .discussion("Registers one server named cua-driver with each agent found (through the agent's own CLI, or by merging into Cursor's or Droid's mcp.json without touching other entries) and installs the skill pack. For Droid it also rates each action tool medium in ~/.factory/settings.json, so `droid exec --auto medium` runs them. An agent already connected, including under the older Claude Code name cua-computer-use, is left alone, so it is safe to run again. An agent whose cua-driver server launches a different Cua Driver, such as the one inside Cua Spaces, is reported as using another Cua Driver and left as is; --replace switches Claude Code, Codex and Cursor to this one the way Set up in Cua Spaces does, backing up the config file first. One agent failing does not stop the others; the exit code is non-zero only when an agent was found and none could be connected.")
        .opts(&[
            opt("client", "String", "Connect only this agent (claude, codex, cursor or droid). Repeat for several."),
            flag("dry-run", "Show what would be connected without changing anything."),
            flag("replace", "Switch an agent that uses another Cua Driver, such as the one inside Cua Spaces, to this one."),
            JSON_OUTPUT,
        ])
        .examples(&[
            ("connect", "Connect every agent found on this computer"),
            ("connect --client claude --dry-run", "Show what would change for Claude Code"),
            ("connect --json", "Print the result for each agent as JSON"),
            ("connect --replace", "Switch agents that use another Cua Driver to this one"),
        ])
        .manifest("Connect Claude Code, Codex, Cursor and Factory Droid to Cua Driver: add it to each agent that is installed and install the skill pack. Safe to run again.", &[
            ("--client", "string", "Connect only this agent (claude, codex, cursor or droid). Repeat for several. Default: every agent found."),
            ("--dry-run", "flag", "Show what would be connected without changing anything."),
            ("--replace", "flag", "Switch an agent that uses another Cua Driver, such as the one inside Cua Spaces, to this one."),
            ("--json", "flag", "Emit machine-readable output."),
        ]),
    cmd("mcp-config", "Print client-specific connection guidance (MCP config where supported) and install the skill pack for that agent.")
        .discussion("Supported clients include claude, codex, cursor, antigravity, openclaw, opencode, hermes, pi, prime-agent, qwen, droid, zcode, and deepseek-harness. With --client, the cua-driver skill pack is also installed for that agent (not for qwen, droid or zcode, which have no skills folder), and one line on stderr says where; --no-skills skips it.")
        .opts(&[
            opt("client", "String", "Client name to print configuration for."),
            flag("no-skills", "With --client, do not install the cua-driver skill pack for that agent."),
        ])
        .examples(&[
            ("mcp-config", "Print a generic mcpServers entry"),
            ("mcp-config --client codex", "Print setup for Codex and install its skill pack"),
            ("mcp-config --client codex --no-skills", "Print setup for Codex only"),
        ])
        .manifest("Print client-specific connection guidance (MCP config where supported) and, with --client, install the skill pack for that agent.", &[
            ("--client", "string", "One of: claude, codex, cursor, hermes, antigravity, openclaw, opencode, pi, prime-agent, qwen, droid, zcode, deepseek-harness. Omit for the generic snippet."),
            ("--no-skills", "flag", "With --client, do not install the cua-driver skill pack for that agent."),
        ]),
    cmd("recording", "Control trajectory recording on a running daemon.")
        .discussion("Recording state lives in the required daemon and survives client reconnects.")
        .opts(&[SOCKET])
        .default_sub("status")
        .examples(&[("recording", "Print the current recording state")])
        .manifest("Recording sub-API: start | stop | status | render.", &[
            ("subcommand", "positional-string", "One of: start, stop, status, render. Default: status."),
            M_SOCKET,
        ])
        .subs(&[
            cmd("start", "Start trajectory recording to a directory.")
                .args(&[arg("output-dir", "Path", "Directory to write turn folders into.")])
                .opts(&[flag("video", "Also record the screen to recording.mp4, which `recording render` reads.")])
                .examples(&[
                    ("recording start ~/cua-trajectories/demo1", "Record turns into a directory"),
                    ("recording start ~/cua-trajectories/demo1 --video", "Also record recording.mp4 for `recording render`"),
                ]),
            cmd("stop", "Stop trajectory recording.").examples(&[("recording stop", "Stop recording")]),
            cmd("status", "Print the current recording state.").examples(&[("recording status", "Print the recording state")]),
            cmd("render", "Render a recorded trajectory directory to an MP4.")
                .discussion("This pure file-to-file path does not require a running daemon.")
                .args(&[
                    arg("input-dir", "Path", "Trajectory directory containing recorded turn folders."),
                    arg("out-mp4", "Path", "Output MP4 path."),
                ])
                .opts(&[
                    opt("scale", "Number", "Scale factor for rendered frames."),
                    flag("no-zoom", "Disable cursor/action zoom effects in the rendered video."),
                    flag("fast-forward", "Play each recorded action and the 1.5 s after it at real speed, and squeeze each idle stretch between actions into 0.6 s labelled with its real length."),
                ])
                .examples(&[("recording render ~/cua-trajectories/demo1 demo1.mp4", "Render a recorded trajectory to MP4")]),
        ]),
    cmd("config", "Read or mutate persistent driver configuration.")
        .discussion("Without a subcommand, prints the full config.")
        .opts(&[SOCKET])
        .default_sub("show")
        .examples(&[("config", "Print the full config")])
        .manifest("Read / write the persistent driver config.", &[
            ("subcommand", "positional-string", "show | get | set | reset"),
            ("key", "positional-string", "Config key (for get/set)."),
            ("value", "positional-string", "Config value (for set)."),
            M_SOCKET,
        ])
        .subs(&[
            cmd("show", "Print the full config.").examples(&[("config show", "Print the full config")]),
            cmd("get", "Print one config key.").args(&[arg("key", "String", "Config key to read.")]).examples(&[("config get max_image_dimension", "Print one key")]),
            cmd("set", "Set one config key.")
                .discussion("New packed MCP sessions use image.format (png or jpeg) and image.quality (1 to 95) for screenshots. Use default to restore png or JPEG quality 85. Session flags override saved settings and explicit tool arguments take precedence. cursor.badges (minimal, verbose, off) sets the agent cursor badge for every cursor at once; minimal is the default. get_window_state.max_elements and get_window_state.max_depth save the node budget and depth cap for get_window_state reads that omit them and pass no query or full_output; each is bounded by the platform walk cap (max_elements 2000 on macOS, 5000 on Windows and Linux; max_depth 25 on macOS and Windows, uncapped on Linux), and 0 or default clears it. get_window_state.timeout_ms saves the tree walk budget (100 to 120000 ms) for every read that omits timeout_ms, including run_steps observe. Use 0 or default to restore 1000 ms (2000 on the first Linux read, 4000 for Chromium/Electron). A value passed on the call always wins.")
                .args(&[arg("key", "String", "Config key to write."), arg("value", "String", "Value to store.")])
                .examples(&[
                    ("config set image.format jpeg", "Default to JPEG screenshots in new packed MCP sessions"),
                    ("config set image.quality 75", "Set the default JPEG quality"),
                    ("config set max_image_dimension 1568", "Downscale screenshots to at most 1568 px"),
                    ("config set cursor.badges verbose", "Always show the session name under the agent cursor"),
                    ("config set get_window_state.max_elements 2000", "Walk up to 2000 nodes when a read omits max_elements"),
                ]),
            cmd("reset", "Reset config to defaults.").examples(&[("config reset", "Restore the defaults")]),
        ]),
    cmd("telemetry", "Inspect or change content-free product telemetry.")
        .discussion("Telemetry is default-on. Disable retains the pseudonymous installation ID; reset-id erases the ID and event markers while preserving the preference.")
        .examples(&[("telemetry status", "Show the effective telemetry setting")])
        .manifest("Inspect or change content-free telemetry and its pseudonymous installation identity.", &[
            ("subcommand", "positional-string", "enable | disable | status | reset-id | inspect"),
            ("event", "positional-string", "Fixed event name for inspect."),
            ("--json", "flag", "Emit machine-readable status or inspection output."),
        ])
        .subs(&[
            cmd("enable", "Persistently enable telemetry.").examples(&[("telemetry enable", "Enable telemetry")]),
            cmd("disable", "Persistently disable every telemetry request.")
                .discussion("Retains the local installation ID.")
                .examples(&[("telemetry disable", "Disable every telemetry request")]),
            cmd("status", "Show the effective setting and redacted identity state.")
                .opts(&[flag("json", "Emit JSON.")])
                .examples(&[("telemetry status --json", "Show the setting as JSON")]),
            cmd("reset-id", "Erase the installation ID and event markers.")
                .discussion("The persisted enabled/disabled preference is retained.")
                .examples(&[("telemetry reset-id", "Erase the installation ID")]),
            cmd("inspect", "Build a fixed event payload without sending it.")
                .discussion("The distinct ID is replaced with a redacted placeholder.")
                .args(&[arg("event", "String", "Fixed telemetry event name.")])
                .opts(&[flag("json", "Emit JSON (the only output format; pass it for forward compatibility).")])
                .examples(&[("telemetry inspect cua_driver_cli_completed --json", "Show the payload of one event without sending it")]),
        ]),
    cmd("check-update", "Check whether a newer cua-driver release is available.")
        .discussion("Read-only. Uses the same update-state payload as the check_for_update MCP tool.")
        .opts(&[
            flag("json", "Emit a machine-readable JSON payload."),
            flag("no-cache", "Skip the 1-hour on-disk cache and look up the latest release again."),
        ])
        .examples(&[
            ("check-update", "Check for a newer release"),
            ("check-update --json --no-cache", "Check now, as JSON"),
        ])
        .manifest("Read-only release-check verb (mirror of the check_for_update MCP tool).", &[
            M_JSON_CHECK,
            ("--no-cache", "flag", "Force a fresh GitHub round-trip."),
        ]),
    cmd("update", "Check for an update and optionally apply it.")
        .discussion("The apply path delegates to the canonical platform installer scripts.")
        .opts(&[
            flag("apply", "Download and install the latest release when one is available."),
            flag("json", "Emit the structured update-state payload."),
        ])
        .examples(&[
            ("update", "Check and print the install command"),
            ("update --apply", "Install the latest release"),
        ])
        .manifest("Check GitHub for a newer release; with --apply, download and install via the canonical installer.", &[
            ("--apply", "flag", "Apply the update."),
            M_JSON_CHECK,
        ]),
    cmd("channel", "Inspect or change the stable/nightly update channel.")
        .discussion("Selection is persistent but never installs by itself; use cua-driver update --apply after changing it.")
        .default_sub("status")
        .examples(&[("channel", "Show the selected release channel")])
        .manifest("Inspect or persist the stable/nightly release channel.", &[
            ("subcommand", "positional-string", "status | set. Default: status."),
            ("channel", "positional-string", "stable | nightly (required for set)."),
            ("--json", "flag", "Emit machine-readable channel state."),
        ])
        .subs(&[
            cmd("status", "Show selected and current release channels.").opts(&[JSON_CHANNEL]).examples(&[("channel status --json", "Show the channels as JSON")]),
            cmd("set", "Save stable or nightly as the update channel.")
                .args(&[arg("channel", "String", "Release channel: stable or nightly.")])
                .opts(&[JSON_CHANNEL])
                .examples(&[("channel set nightly", "Follow nightly builds (then run update --apply)")]),
        ]),
    cmd("doctor", "Run platform-aware diagnostic probes.")
        .discussion("Exit code is non-zero when any probe is an error. On macOS it warns about other copies of CuaDriver.app that macOS can launch instead of the installed one, and about permission rows tied to a different path or version.")
        .opts(&[
            JSON_REPORT,
            flag("fix", "macOS: make LaunchServices forget every other copy of CuaDriver.app. No files are deleted."),
        ])
        .examples(&[
            ("doctor", "Run the diagnostic probes"),
            ("doctor --json", "Emit the probe report as JSON"),
            ("doctor --fix", "macOS: make macOS forget extra copies of the app (deletes no files)"),
        ])
        .manifest("Self-diagnose probes for runtime prerequisites (permissions, accessibility, capture, etc.).", &[
            M_JSON_REPORT,
            ("--fix", "flag", "macOS: make LaunchServices forget every other copy of CuaDriver.app (no files are deleted)."),
        ]),
    cmd("test", "Alias of `cua-driver doctor`.")
        .discussion("Runs the same probes with the same exit code. The installers call it as their last step.")
        .opts(&[JSON_REPORT])
        .examples(&[("test", "Run the diagnostic probes"), ("test --json", "Emit the probe report as JSON")])
        .manifest("Alias of `doctor`.", &[M_JSON_REPORT]),
    cmd("diagnose", "Alias of `cua-driver doctor`.")
        .discussion("Prints the same probe report. On macOS, `cua-driver permissions status` reports Accessibility and Screen Recording access.")
        .opts(&[JSON_REPORT])
        .examples(&[("diagnose", "Print the probe report to paste into an issue")])
        .manifest("Alias of `doctor`.", &[M_JSON_REPORT]),
    cmd("autostart", "Manage platform-native daemon autostart.")
        .discussion("Windows registers a logon Scheduled Task. macOS and Linux currently print manual-recipe guidance.")
        .examples(&[("autostart status", "Check the autostart entry")])
        .manifest("Platform-native auto-start so `cua-driver serve` comes up on every logon.", &[("subcommand", "positional-string", "enable | disable | status | kick")])
        .subs(&[
            cmd("enable", "Register the autostart entry.").examples(&[("autostart enable", "Start the daemon at every logon")]),
            cmd("disable", "Remove the autostart entry.").examples(&[("autostart disable", "Remove the autostart entry")]),
            cmd("status", "Print whether autostart is registered and running.")
                .discussion("`not-registered` is emitted only when Task Scheduler explicitly reports that the named task does not exist. If the task cannot be inspected, the command exits non-zero and reports `permission-denied` or `unknown` together with the original diagnostic.")
                .examples(&[("autostart status", "Check the autostart entry")]),
            cmd("kick", "Start the autostart entry now without re-logging.").examples(&[("autostart kick", "Start the entry now")]),
        ]),
    cmd("kwin-capture", "Turn exact KWin window capture and activation on or off (Linux).")
        .discussion("Off by default on every KWin release. The setting is read on every call, so no restart is needed; on waits up to about five seconds for KWin to grant it on KWin 6.7 and older, then prints the status line either way. Only this command changes it; set_config cannot.")
        .default_sub("status")
        .examples(&[("kwin-capture", "Show whether exact KWin window capture is on")])
        .manifest("Turn exact KWin window capture and activation on or off without a restart (Linux).", &[
            ("subcommand", "positional-string", "status | on | off. Default: status."),
            ("--override-portal-deny", "flag", "With on: ignore a screenshot Deny saved in the desktop portal."),
        ])
        .subs(&[
            cmd("status", "Show the setting, the desktop entry and the Cua KWin helper. The default subcommand.")
                .examples(&[("kwin-capture status", "Show the setting, the desktop entry and the Cua KWin helper")]),
            cmd("on", "Turn it on; on KWin 6.7 and older also write the desktop entry KWin checks.")
                .discussion("A screenshot Deny saved in the desktop portal keeps it off unless --override-portal-deny is given. Also loads the Cua KWin helper, when it is installed, and has KWin start it with every session.")
                .opts(&[flag("override-portal-deny", "Ignore a screenshot Deny saved in the desktop portal.")])
                .examples(&[("kwin-capture on", "Turn exact KWin window capture on")]),
            cmd("off", "Turn it off, remove the desktop entry and unload the Cua KWin helper.").examples(&[("kwin-capture off", "Turn exact KWin window capture off")]),
        ]),
    cmd("skills", "Install, update, inspect, or remove the optional agent skill pack.")
        .discussion("The install script never touches agent skill directories automatically.")
        .default_sub("status")
        .examples(&[("skills", "Report skill-pack state")])
        .manifest("Manage the cua-driver agent skill pack (install / update / uninstall / status / path).", &[("subcommand", "positional-string", "install | update | uninstall | status | path. Default: status.")])
        .subs(&[
            cmd("install", "Fetch the versioned skill pack and link detected agents.")
                .opts(&[
                    SKILLS_FROM,
                    ALL_PLATFORMS,
                    flag("force", "Re-fetch the skill pack even when the local copy is current."),
                ])
                .examples(&[
                    ("skills install", "Install the skill pack and link detected agents"),
                    ("skills install --from=main", "Install the latest skill pack from main"),
                ]),
            cmd("update", "Refresh the local skill pack and links.")
                .discussion("Always re-fetches; takes the same options as install.")
                .opts(&[SKILLS_FROM, ALL_PLATFORMS])
                .examples(&[("skills update", "Refresh the skill pack and links")]),
            cmd("uninstall", "Remove agent skill links.")
                .opts(&[flag("all", "Also delete the local skill-pack copy.")])
                .examples(&[("skills uninstall --all", "Remove the links and the local copy")]),
            cmd("status", "Report local skill-pack and per-agent link state.").examples(&[("skills status", "Report skill-pack and link state")]),
            cmd("path", "Print the local skill-pack path.").examples(&[("skills path", "Print the skill-pack path")]),
        ]),
    cmd("perception", "Manage the optional cua-perception worker and parse a local PNG with it.")
        .discussion("parse_visual_regions and perception parse need the worker. The Driver never downloads it by itself.")
        .examples(&[("perception install", "Install the optional visual parser")])
        .manifest("Install, inspect and remove the optional cua-perception worker, and parse a local PNG with it. A parse creates no Driver capture or action authority.", &[
            ("subcommand", "positional-string", "install | status | remove | parse."),
            ("version", "positional-string", "With install: the cua-perception release to install. Default: the release this Driver was built for."),
            ("--local", "string", "With install: a bundle archive or directory you built, installed without a signature check."),
            ("--image", "string", "With parse: local PNG path."),
            ("--capture", "string", "With parse: local capture source metadata JSON path."),
            ("--json", "flag", "With status: machine-readable output. Required by parse, which emits canonical visual-regions JSON with local-input provenance."),
        ])
        .subs(&[
            cmd("install", "Download, verify and install the worker bundle.")
                .discussion("Verifies the publisher signature over the release catalog and the archive's exact size and SHA-256 before unpacking, then swaps the bundle into place. A running Driver uses it from the next parse. The bundle includes AGPL-3.0-only model files; its licenses are in the notices directory.")
                .args(&[optional_arg("version", "String", "cua-perception release to install. Default: the release this Driver was built for.")])
                .opts(&[opt("local", "Path", "Bundle archive or directory you built, installed without a signature check.")])
                .examples(&[
                    ("perception install", "Install the release this Driver was built for"),
                    ("perception install --local cua-perception.tar.gz", "Install a bundle you built"),
                ]),
            cmd("status", "Show the installed version, source and path.")
                .opts(&[JSON_OUTPUT])
                .examples(&[("perception status --json", "Report the installed bundle as JSON")]),
            cmd("remove", "Delete the installed bundle.").examples(&[("perception remove", "Delete the installed bundle")]),
            cmd("parse", "Parse one local PNG into canonical visual regions.")
                .discussion("Requires --json. The capture file supplies source metadata only. The image does not become a Driver capture, and the result is marked ineligible for Driver action authority.")
                .opts(&[
                    opt("image", "Path", "Local PNG path.").required(),
                    opt("capture", "Path", "Local capture source metadata JSON path.").required(),
                    flag("json", "Emit canonical visual-regions JSON with local-input provenance."),
                ])
                .examples(&[("perception parse --image screen.png --capture capture.json --json", "Parse a PNG into visual regions")]),
        ]),
    cmd("manifest", "Emit a stable JSON description of the CLI surface.")
        .discussion("Consumers can use this instead of hardcoding launch arguments such as the MCP invocation.")
        .opts(&[flag("pretty", "Pretty-print JSON.").short("p")])
        .examples(&[("manifest --pretty", "Print the CLI surface as JSON")])
        .manifest("Emit this machine-readable description of the CLI surface.", &[("--pretty", "flag", "Pretty-print the JSON.")]),
    cmd("dump-docs", "Output machine-readable CLI and MCP documentation JSON.")
        .discussion("Used by the docs generator to keep reference pages in sync with the live binary.")
        .opts(&[
            opt("type", "String", "Which docs to emit: all, cli, or mcp.").default("all"),
            flag("pretty", "Pretty-print JSON.").short("p"),
        ])
        .examples(&[("dump-docs --type cli --pretty", "Print the CLI documentation JSON")])
        .manifest("Dump every registered tool's docs as one document (markdown by default, JSON with --type json).", &[
            ("--pretty", "flag", "Pretty-print."),
            ("--type", "string", "Output type."),
        ]),
];

/// The order `manifest` lists [`COMMANDS`] in, kept for its consumers.
#[rustfmt::skip]
const MANIFEST_ORDER: &[&str] = &["mcp", "serve", "stop", "grant", "revoke", "status", "sessions", "list-tools", "describe", "call", "connect", "mcp-config", "manifest", "recording", "dump-docs", "update", "check-update", "channel", "doctor", "test", "diagnose", "permissions", "config", "telemetry", "autostart", "kwin-capture", "skills", "perception"];

#[rustfmt::skip]
const EXIT_CODES: &[(i32, &str)] = &[
    (0, "Success."),
    (1, "Failure: the daemon is not running or is incompatible, a tool call returned an error, or the operation failed. `call` and direct tool invocations exit with the daemon's result code (1 on a tool error); `update --apply` passes through the installer's status."),
    (2, "Invalid input: tool arguments that are not valid JSON, an unknown `mcp-config` client, or an `update --apply` refused on a local development install."),
    (64, "Usage error: an unknown or missing subcommand or argument, or conflicting flags (for example `revoke` without exactly one of `--session`, `--grant`, or `--all`, or an authorization flag passed to `mcp`)."),
];

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn each(commands: &'static [Cmd], parents: &str, check: &mut dyn FnMut(&str, &'static Cmd)) {
        for command in commands {
            let path = format!("{parents} {}", command.name);
            check(path.trim_start(), command);
            each(command.subs, &path, check);
        }
    }

    #[test]
    fn every_command_has_examples_that_use_only_its_documented_options() {
        each(COMMANDS, "", &mut |path, command| {
            assert!(!command.examples.is_empty(), "{path} has no examples");
            for (example, description) in command.examples {
                assert!(!example.contains('\u{2014}') && !description.contains('\u{2014}'));
                let words: Vec<&str> = example.split_whitespace().collect();
                let matched = walk(&words);
                let named = names(&matched);
                assert!(!matched.is_empty(), "{example}: unknown command");
                assert!(
                    path.starts_with(&named) || named.starts_with(path),
                    "{example} is listed under {path}"
                );
                for flag in words.iter().filter_map(|word| word.strip_prefix("--")) {
                    let flag = flag.split('=').next().unwrap();
                    assert!(
                        matched
                            .last()
                            .unwrap()
                            .opts
                            .iter()
                            .any(|opt| opt.name == flag),
                        "{example}: --{flag} is not documented on {named}"
                    );
                }
            }
        });
        let codes: Vec<i32> = EXIT_CODES.iter().map(|(code, _)| *code).collect();
        assert_eq!(codes, [0, 1, 2, 64]);
    }

    #[test]
    fn default_subcommands_exist() {
        each(COMMANDS, "", &mut |path, command| {
            if let Some(default) = command.default_sub {
                assert!(find(command.subs, default).is_some(), "{path} {default}");
            }
        });
    }

    #[test]
    fn help_and_manifest_name_every_command() {
        let table: BTreeSet<&str> = COMMANDS.iter().map(|command| command.name).collect();
        assert_eq!(table.len(), COMMANDS.len());
        assert_eq!(table, MANIFEST_ORDER.iter().copied().collect());
        let help = top_level_help();
        let listed = help
            .lines()
            .find_map(|line| line.strip_prefix("Subcommands: "));
        let mut listed: BTreeSet<&str> = listed.unwrap().split(", ").collect();
        assert!(listed.insert("dump-docs"));
        assert_eq!(table, listed);
        assert!(help.starts_with(concat!("cua-driver ", env!("CARGO_PKG_VERSION"), " ")));
    }

    #[test]
    fn manifest_has_the_shape_its_consumers_read() {
        let manifest = manifest();
        assert_eq!(manifest["schema_version"], "1");
        assert_eq!(manifest["binary_version"], env!("CARGO_PKG_VERSION"));
        let linux = cfg!(target_os = "linux");
        assert_eq!(
            manifest["features"],
            json!({
                "wayland_native": linux,
                "portal_input": linux && cfg!(feature = "portal-input"),
                "portal_capture": linux && cfg!(feature = "portal-capture"),
            })
        );
        assert!(manifest["mcp_invocation"]["command"].is_string());
        assert_eq!(
            manifest["mcp_invocation"]["args"],
            json!(["mcp", "--legacy-mcp"])
        );
        for entry in manifest["subcommands"].as_array().unwrap() {
            assert!(
                entry["name"].is_string() && entry["args"].is_array(),
                "{entry}"
            );
            assert_ne!(entry["description"], "", "{entry}");
        }
    }
}
