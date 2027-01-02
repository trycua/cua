// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua-driver dump-docs`: the clap definition and the MCP tools as JSON, in
//! the schema `scripts/docs-generators` renders.

use clap::builder::StyledStr;
use clap::{Arg, Command, CommandFactory};
use serde_json::{json, Value};
use std::any::TypeId;

const EXIT_CODES: [(i32, &str); 4] = [
    (0, "Success."),
    (1, "Failure: the daemon is not running or is incompatible, a tool returned an error, or the operation failed."),
    (2, "Invalid input: an agent name `connect` or `mcp-config` does not know. Also a local build refusing `update --apply`."),
    (64, "Usage error: an unknown or missing command, option or value, or conflicting options."),
];

pub(super) fn cli() -> Value {
    let mut root = super::Cli::command();
    root.build();
    json!({
        "name": root.get_name(),
        "version": env!("CARGO_PKG_VERSION"),
        "abstract": text(root.get_about()),
        "commands": subcommands(&root),
        "exit_codes": EXIT_CODES.map(|(code, meaning)| json!({ "code": code, "meaning": meaning })),
    })
}

/// The three MCP tools.
pub(super) fn mcp() -> Value {
    let inventory = cua_driver_live::tool_list();
    let tools = inventory["tools"].as_array().into_iter().flatten();
    let tools = tools.map(|tool| {
        let hint = |name: &str| json!(tool["annotations"][name] == true);
        json!({
            "name": tool["name"],
            "description": tool["description"],
            "input_schema": tool["inputSchema"],
            "read_only": hint("readOnlyHint"),
            "destructive": hint("destructiveHint"),
            "idempotent": hint("idempotentHint"),
        })
    });
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "tools": tools.collect::<Value>(),
    })
}

fn subcommands(command: &Command) -> Value {
    command.get_subcommands().map(describe).collect()
}

fn describe(command: &Command) -> Value {
    let about = text(command.get_about());
    let long = text(command.get_long_about());
    let args = |keep: fn(&Arg) -> bool| -> Value {
        command
            .get_arguments()
            .filter(|arg| arg.get_id() != "help" && keep(arg))
            .map(argument)
            .collect()
    };
    json!({
        "name": command.get_name(),
        "abstract": about,
        "discussion": long.strip_prefix(&about).unwrap_or(&long).trim_start_matches('.').trim(),
        "hidden": command.is_hide_set(),
        "arguments": args(Arg::is_positional),
        "options": args(|arg| !arg.is_positional() && takes_value(arg)),
        "flags": args(|arg| !arg.is_positional() && !takes_value(arg)),
        "subcommands": subcommands(command),
        "subcommand_optional": command.has_subcommands() && !command.is_subcommand_required_set(),
        "after_help": text(command.get_after_help()),
    })
}

fn takes_value(arg: &Arg) -> bool {
    arg.get_action().takes_values()
}

fn argument(arg: &Arg) -> Value {
    let name = match arg.get_long() {
        Some(long) => long.to_owned(),
        None => arg
            .get_value_names()
            .map_or_else(|| arg.get_id().to_string(), |names| names[0].to_string()),
    };
    let mut docs = json!({
        "name": name,
        "short_name": arg.get_short().map(String::from),
        "help": text(arg.get_long_help().or(arg.get_help())),
        "default_value": false,
        "hidden": arg.is_hide_set(),
    });
    if takes_value(arg) {
        let default = arg.get_default_values().first();
        docs["default_value"] = json!(default.map(|value| value.to_string_lossy()));
        docs["type"] = json!(value_type(arg));
        docs["possible_values"] = arg
            .get_possible_values()
            .iter()
            .map(|value| json!(value.get_name()))
            .collect();
        docs["is_optional"] = json!(!arg.is_required_set());
        docs["repeatable"] = json!(matches!(arg.get_action(), clap::ArgAction::Append));
    }
    docs
}

fn is_integer(arg: &Arg) -> bool {
    let id = arg.get_value_parser().type_id();
    [TypeId::of::<u8>(), TypeId::of::<u16>(), TypeId::of::<u32>()]
        .iter()
        .any(|integer| id == *integer)
}

pub(super) fn is_number(arg: &Arg) -> bool {
    is_integer(arg) || arg.get_value_parser().type_id() == TypeId::of::<f64>()
}

fn value_type(arg: &Arg) -> &'static str {
    let id = arg.get_value_parser().type_id();
    if is_integer(arg) {
        "integer"
    } else if is_number(arg) {
        "number"
    } else if id == TypeId::of::<std::path::PathBuf>()
        || arg
            .get_value_names()
            .is_some_and(|names| names[0] == "PATH")
    {
        "path"
    } else {
        "string"
    }
}

fn text(styled: Option<&StyledStr>) -> String {
    styled
        .map(|text| text.to_string().trim().to_owned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mcp_reference_is_the_three_tools() {
        let docs = mcp();
        let names: Vec<_> = docs["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["apps", "computer", "browser"]);
        assert!(docs["tools"][1]["input_schema"]["properties"]["target"].is_object());
    }

    /// The reference pages render one section per command from these fields.
    #[test]
    fn every_visible_command_is_documented_once_with_an_example() {
        fn check(commands: &Value, path: &str) {
            for command in commands.as_array().unwrap() {
                let path = format!("{path} {}", command["name"].as_str().unwrap());
                if command["hidden"] == true {
                    continue;
                }
                assert_ne!(command["abstract"], "", "{path}");
                let after = command["after_help"].as_str().unwrap();
                assert!(
                    after.starts_with("Examples:") && after.contains(&path),
                    "{path}: {after}"
                );
                for kind in ["arguments", "options", "flags"] {
                    for argument in command[kind].as_array().unwrap() {
                        assert_ne!(argument["help"], "", "{path} {argument}");
                    }
                }
                check(&command["subcommands"], &path);
            }
        }
        let docs = cli();
        check(&docs["commands"], "cua-driver");
        let command = |name: &str| {
            let commands = docs["commands"].as_array().unwrap();
            commands
                .iter()
                .find(|command| command["name"] == name)
                .unwrap()
                .clone()
        };
        let config = command("config");
        assert_eq!(config["options"][0]["name"], "socket");
        // An inherited option is documented on each subcommand that accepts it.
        assert_eq!(config["subcommands"][0]["options"][0]["name"], "socket");
        assert_eq!(config["subcommand_optional"], true);
        assert_eq!(command("autostart")["subcommand_optional"], false);
        assert_eq!(command("dump-docs")["options"][0]["default_value"], "all");
        assert_eq!(command("dump-docs")["flags"][0]["short_name"], "p");
    }
}
