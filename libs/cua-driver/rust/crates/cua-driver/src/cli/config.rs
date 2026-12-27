// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua-driver config`: the `get_config` and `set_config` tools of the
//! running daemon.

use super::{exit, print_json, tools, usage};
use serde_json::{json, Value};

const KEYS: &str = "max_image_dimension, image.format, image.quality, version, platform, get_window_state.max_elements, get_window_state.max_depth, get_window_state.timeout_ms";

pub(super) fn run<'a>(socket_path: &str, mut words: impl Iterator<Item = &'a str>) {
    tools::require_daemon(socket_path, || {
        format!(
            "Cua Driver daemon is not running on {socket_path}.\n{}",
            tools::daemon_start_hint(socket_path)
        )
    });

    let get = || {
        let mut result = call(socket_path, "get_config", json!({}));
        match result.get_mut("structuredContent") {
            Some(config) => config.take(),
            None => {
                eprintln!("get_config: no structured content returned");
                exit(1);
            }
        }
    };
    match words.next().unwrap_or("show") {
        "show" | "" => print_json(&get(), true),
        "get" => {
            let Some(key) = words.next() else {
                eprintln!("Usage: cua-driver config get <key>");
                usage(format!("Keys: {KEYS}, cursor.badges"));
            };
            let config = get();
            let value = if key.contains('.') {
                key.split('.')
                    .try_fold(&config, |node, part| node.get(part))
            } else {
                config.get(key)
            };
            match value {
                Some(Value::String(text)) => println!("{text}"),
                Some(value) => println!("{value}"),
                None => {
                    eprintln!("Unknown config key: {key}");
                    usage(format!(
                        "Available keys: {KEYS}, agent_cursor.enabled, cursor.badges"
                    ));
                }
            }
        }
        "set" => {
            let Some(key) = words.next() else {
                usage("Usage: cua-driver config set <key> <value>");
            };
            let Some(value) = words.next() else {
                usage(format!("Usage: cua-driver config set {key} <value>"));
            };
            // A bare word is a string.
            let value = serde_json::from_str(value).unwrap_or_else(|_| json!(value));
            set(socket_path, json!({ key: value }));
            println!("Config updated.");
            print_json(&get(), true);
        }
        "reset" => {
            // An absent key keeps its value, so every default is sent.
            set(socket_path, json!({ "max_image_dimension": 0 }));
            set(
                socket_path,
                json!({
                    "image.format": "default",
                    "image.quality": "default",
                    "cursor.badges": "default",
                    "get_window_state.max_elements": "default",
                    "get_window_state.max_depth": "default",
                    "get_window_state.timeout_ms": "default",
                }),
            );
            println!("Config reset to defaults.");
            print_json(&get(), true);
        }
        other => usage(format!(
            "Unknown config subcommand '{other}'. Valid: show, get <key>, set <key> <value>, reset"
        )),
    }
}

fn call(socket_path: &str, tool: &str, args: Value) -> Value {
    let request = tools::tool_request(tool, args);
    let response = crate::serve::send_request(socket_path, &request).unwrap_or_else(|error| {
        eprintln!("Cua Driver daemon request on {socket_path} failed: {error}");
        exit(1);
    });
    if !response.ok {
        match response.error {
            Some(error) => eprintln!("{error}"),
            None => eprintln!("daemon rejected {tool}"),
        }
        exit(response.exit_code.unwrap_or(1));
    }
    response.result.unwrap_or_else(|| {
        eprintln!("{tool}: daemon returned no result");
        exit(1);
    })
}

/// A rejected write must never report success.
fn set(socket_path: &str, args: Value) {
    let result = call(socket_path, "set_config", args);
    if result["isError"] == true {
        let content = result["content"].as_array().into_iter().flatten();
        let message = content.filter_map(|item| item["text"].as_str()).next();
        eprintln!("{}", message.unwrap_or("set_config failed"));
        exit(1);
    }
}
