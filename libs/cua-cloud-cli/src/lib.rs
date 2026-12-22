// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Standalone Cua Cloud CLI (`cua`) for dedicated macOS environments.

pub mod auth;
pub mod cli;
pub mod client;
pub mod commands;
pub mod config;
pub mod credentials;
pub mod error;
pub mod plugin;

use std::ffi::OsString;

use clap::Parser;
use clap::error::ErrorKind;

use crate::cli::{Cli, Command};
use crate::commands::RuntimeContext;
use crate::error::{CliError, exit_code};
use crate::plugin::{BUILTIN_COMMANDS, dispatch_external, legacy_mcp_hint};

/// Run the CLI using the current process arguments and return the exit code.
pub async fn run() -> i32 {
    let argv: Vec<OsString> = std::env::args_os().collect();
    run_with_argv(&argv).await
}

/// Run the CLI using an explicit argument vector (`argv[0]` is the program name).
pub async fn run_with_argv(argv: &[OsString]) -> i32 {
    let json_flag = argv.iter().any(|a| a == "--json");

    // Intercept non-flag first arguments that are not built-in commands before `clap`
    // parses flags so plugin flags such as `cua spaces --help` or `cua driver -V` pass
    // through verbatim, and so legacy forwarding never opens Cua Cloud credentials.
    if let Some(first) = argv.get(1).and_then(|s| s.to_str())
        && !first.starts_with('-')
    {
        if first == "serve-mcp" {
            let err = CliError::InvalidArg(legacy_mcp_hint().to_string());
            eprintln!("{}", err.render(json_flag));
            return err.exit_code();
        }
        if !BUILTIN_COMMANDS.contains(&first) {
            return match dispatch_external(first, &argv[2..]) {
                Ok(code) => code,
                Err(err) => {
                    eprintln!("{}", err.render(json_flag));
                    err.exit_code()
                }
            };
        }
    }

    let parsed = match Cli::try_parse_from(argv) {
        Ok(cli) => cli,
        Err(err) => match err.kind() {
            ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => {
                print!("{err}");
                return exit_code::OK;
            }
            _ => {
                if json_flag {
                    let wrapped = CliError::InvalidArg(err.to_string().trim().to_string());
                    eprintln!("{}", wrapped.render(true));
                } else {
                    eprint!("{err}");
                }
                return exit_code::INVALID_ARG;
            }
        },
    };

    let json = parsed.global.json;
    let outcome = dispatch_parsed(parsed).await;
    match outcome {
        Ok(code) => code,
        Err(err) => {
            eprintln!("{}", err.render(json));
            err.exit_code()
        }
    }
}

async fn dispatch_parsed(parsed: Cli) -> error::Result<i32> {
    if let Command::External(args) = parsed.command {
        let Some(first) = args.first() else {
            return Err(CliError::InvalidArg("missing command".to_string()));
        };
        let subcmd = first.to_string_lossy();
        let mut trailing: Vec<OsString> = args[1..].to_vec();
        if parsed.global.json {
            trailing.push(OsString::from("--json"));
        }
        if parsed.global.quiet {
            trailing.push(OsString::from("--quiet"));
        }
        return dispatch_external(&subcmd, &trailing);
    }

    let ctx = RuntimeContext::load(parsed.global)?;
    match parsed.command {
        Command::Login(args) => commands::login::run(&ctx, &args).await,
        Command::Create(args) => commands::envs::run_create(&ctx, &args).await,
        Command::Ls(args) => commands::envs::run_ls(&ctx, &args).await,
        Command::Fork(args) => commands::envs::run_fork(&ctx, &args).await,
        Command::Ssh(args) => commands::attach::run_ssh(&ctx, &args).await,
        Command::Exec(args) => commands::attach::run_exec(&ctx, &args).await,
        Command::View(args) => commands::view::run(&ctx, &args).await,
        Command::Snapshot(args) => commands::envs::run_snapshot(&ctx, &args).await,
        Command::Rm(args) => commands::envs::run_rm(&ctx, &args).await,
        Command::Mcp(args) => commands::mcp::run(&ctx, &args).await,
        Command::External(_) => unreachable!(),
    }
}
