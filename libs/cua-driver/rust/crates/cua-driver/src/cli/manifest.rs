// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua-driver manifest`: how to launch this binary and what its command line
//! accepts, for wrappers that discover both at run time. The command catalog
//! derives from the clap definition.

use clap::{Arg, ArgAction, Command, CommandFactory};
use serde_json::{json, Value};

pub(super) fn build() -> Value {
    let binary = std::env::current_exe()
        .ok()
        .and_then(|path| path.to_str().map(str::to_owned))
        .unwrap_or_else(|| "cua-driver".to_owned());
    let mut root = super::Cli::command();
    root.build();
    let subcommands: Vec<Value> = root
        .get_subcommands()
        .filter(|command| !command.is_hide_set())
        .map(|command| {
            json!({
                "name": command.get_name(),
                "description": command.get_about().map(ToString::to_string).unwrap_or_default(),
                "args": args(command),
            })
        })
        .collect();
    json!({
        // Bumped only when this shape breaks. New fields do not bump it.
        "schema_version": "1",
        "binary_version": env!("CARGO_PKG_VERSION"),
        "binary_path": binary,
        // A version does not say which optional Linux features were compiled
        // in. Hosts read this before they enable native Wayland.
        "features": features(
            cfg!(target_os = "linux"),
            cfg!(feature = "portal-input"),
            cfg!(feature = "portal-capture"),
        ),
        // Wrappers call individual tools such as `click`, so they get the full
        // registry. LLM clients launch plain `cua-driver mcp`.
        "mcp_invocation": { "command": binary, "args": ["mcp", "--legacy-mcp"] },
        "subcommands": subcommands,
    })
}

fn features(linux: bool, portal_input: bool, portal_capture: bool) -> Value {
    json!({
        "wayland_native": linux,
        "portal_input": linux && portal_input,
        "portal_capture": linux && portal_capture,
    })
}

/// The arguments of `command`, then its subcommands as one positional
/// argument and the arguments they add.
fn args(command: &Command) -> Vec<Value> {
    let mut found: Vec<Value> = Vec::new();
    collect(command, &mut found);
    found
}

fn collect(command: &Command, found: &mut Vec<Value>) {
    let mut add = |entry: Value| {
        if !found.iter().any(|known| known["name"] == entry["name"]) {
            found.push(entry);
        }
    };
    for arg in command.get_arguments() {
        if !arg.is_hide_set() && arg.get_id() != "help" {
            add(argument(arg));
        }
    }
    let children = || {
        command
            .get_subcommands()
            .filter(|child| !child.is_hide_set())
    };
    let names: Vec<&str> = children().map(Command::get_name).collect();
    if !names.is_empty() {
        add(json!({
            "name": "subcommand",
            "type": "positional-string",
            "description": names.join(" | "),
        }));
    }
    for child in children() {
        collect(child, found);
    }
}

fn argument(arg: &Arg) -> Value {
    let name = match arg.get_long() {
        Some(long) => format!("--{long}"),
        None => arg.get_id().as_str().replace('_', "-"),
    };
    let kind = if arg.is_positional() {
        if name == "json-args" {
            "positional-json"
        } else {
            "positional-string"
        }
    } else if !arg.get_action().takes_values() {
        "flag"
    } else if matches!(arg.get_action(), ArgAction::Append) {
        "repeatable-string"
    } else if super::docs::is_number(arg) {
        "number"
    } else {
        "string"
    };
    json!({
        "name": name,
        "type": kind,
        "description": arg.get_help().map(ToString::to_string).unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_documented_shape_is_stable() {
        let manifest = build();
        assert_eq!(manifest["schema_version"], "1");
        assert_eq!(manifest["binary_version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(
            manifest["features"],
            features(
                cfg!(target_os = "linux"),
                cfg!(feature = "portal-input"),
                cfg!(feature = "portal-capture")
            )
        );
        assert!(manifest["mcp_invocation"]["command"].is_string());
        assert_eq!(
            manifest["mcp_invocation"]["args"],
            json!(["mcp", "--legacy-mcp"])
        );
        for command in manifest["subcommands"].as_array().unwrap() {
            assert!(command["name"].is_string(), "{command}");
            assert_ne!(command["description"], "", "{command}");
            for arg in command["args"].as_array().unwrap() {
                assert_ne!(arg["description"], "", "{command}");
            }
        }
    }

    #[test]
    fn portal_features_are_never_claimed_off_linux() {
        assert_eq!(
            features(false, true, true),
            json!({"wayland_native": false, "portal_input": false, "portal_capture": false})
        );
    }

    /// Consumers match on these names and types.
    #[test]
    fn arguments_keep_their_names_and_types() {
        let manifest = build();
        let has = |command: &str, name: &str, kind: &str| {
            let commands = manifest["subcommands"].as_array().unwrap();
            let entry = commands.iter().find(|entry| entry["name"] == command);
            let args = entry.unwrap_or_else(|| panic!("{command}"))["args"].as_array();
            let found = args.unwrap().iter().filter(|arg| arg["name"] == name);
            let kinds: Vec<_> = found.map(|arg| arg["type"].as_str().unwrap()).collect();
            assert_eq!(kinds, [kind], "{command} {name}");
        };
        has("call", "tool", "positional-string");
        has("call", "json-args", "positional-json");
        has("mcp", "--grant", "repeatable-string");
        has("mcp", "--image-quality", "number");
        has("mcp", "--direct", "flag");
        // Options of the subcommands count, once.
        has("permissions", "subcommand", "positional-string");
        has("permissions", "--socket", "string");
        has("permissions", "--json", "flag");
        has("skills", "--from", "string");
        has("connect", "--client", "repeatable-string");
    }
}
