// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Only core writes MCP results. A platform crate answers with the typed
//! values of [`super`], so the wire format has one author. The scan reads
//! source text, so every host checks all three platforms.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

const PLATFORM_CRATES: [&str; 3] = ["platform-linux", "platform-macos", "platform-windows"];

/// Remove `#[cfg(test)]` items and `//` comments. rustfmt closes an item at
/// the indentation it opened with, so no parser is needed.
fn production(source: &str) -> String {
    let mut kept = String::new();
    let mut lines = source.lines();
    while let Some(line) = lines.next() {
        let code = line.trim_start();
        if code != "#[cfg(test)]" {
            if !code.starts_with("//") {
                kept.push_str(line);
                kept.push('\n');
            }
            continue;
        }
        let indent = &line[..line.len() - code.len()];
        let close = format!("{indent}}}");
        for item in lines.by_ref() {
            // `use a;`, `mod b;` and `fn c() {}` end on the line at the item's
            // own indentation; a block ends at its closing brace.
            let own = item.strip_prefix(indent).unwrap_or(item);
            let nested = own.starts_with(char::is_whitespace);
            let ends = own.ends_with(';') || own.ends_with("{}") || own.ends_with(',');
            if item.starts_with(&close) || (!nested && ends) {
                break;
            }
        }
    }
    kept
}

fn names(source: &str, word: &str) -> bool {
    let part_of_name = |c: char| c.is_alphanumeric() || c == '_';
    source.match_indices(word).any(|(at, _)| {
        !source[..at].ends_with(part_of_name)
            && !source[at + word.len()..].starts_with(part_of_name)
    })
}

/// The files that a `#[cfg(test)] mod name;` in `file` loads.
fn test_modules(file: &Path, source: &str) -> Vec<PathBuf> {
    let directory = file.parent().unwrap();
    let stem = file.file_stem().unwrap();
    let children = if ["mod", "lib"].iter().any(|root| stem == *root) {
        directory.to_owned()
    } else {
        directory.join(stem)
    };
    let mut found = Vec::new();
    let mut lines = source.lines().map(str::trim);
    while let Some(line) = lines.next() {
        if line != "#[cfg(test)]" {
            continue;
        }
        let mut path = None;
        for item in lines.by_ref() {
            if let Some(named) = item.strip_prefix("#[path = \"") {
                path = named.strip_suffix("\"]").map(|named| directory.join(named));
            } else if !item.starts_with("#[") {
                let module = item
                    .strip_suffix(';')
                    .and_then(|item| item.split("mod ").nth(1));
                if let Some(module) = module {
                    found.extend(path.or_else(|| {
                        let flat = children.join(format!("{module}.rs"));
                        let nested = children.join(module).join("mod.rs");
                        [flat, nested].into_iter().find(|path| path.is_file())
                    }));
                }
                break;
            }
        }
    }
    found
}

fn collect(directory: &Path, files: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect(&path, files);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            files.push(path);
        }
    }
}

/// Each production file of the platform crates, as `crate/src/…`, with its
/// code.
fn platform_sources() -> Vec<(String, String)> {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut files = Vec::new();
    for platform in PLATFORM_CRATES {
        collect(&crates.join(platform).join("src"), &mut files);
    }
    let read = |path: PathBuf| {
        let source = std::fs::read_to_string(&path).unwrap();
        (path, source)
    };
    let sources: Vec<_> = files.into_iter().map(read).collect();
    let tests: BTreeSet<_> = sources
        .iter()
        .flat_map(|(path, source)| test_modules(path, source))
        .collect();
    sources
        .into_iter()
        // A test module may have files of its own below it.
        .filter(|(path, _)| {
            !tests
                .iter()
                .any(|test| path == test || path.starts_with(test.with_extension("")))
        })
        .map(|(path, source)| {
            let relative = path.strip_prefix(crates).unwrap();
            let parts: Vec<_> = relative.iter().map(|part| part.to_str().unwrap()).collect();
            (parts.join("/"), production(&source))
        })
        .collect()
}

fn offenders(breaks: impl Fn(&str, &str) -> bool) -> Vec<String> {
    let files = platform_sources().into_iter();
    files
        .filter(|(file, code)| breaks(file, code))
        .map(|(file, _)| file)
        .collect()
}

#[test]
fn no_platform_file_writes_a_tool_result_or_its_content() {
    let users = offenders(|_, code| {
        names(code, "ToolResult") || names(code, "protocol") && names(code, "Content")
    });
    assert!(
        users.is_empty(),
        "these files write a tool result: {users:#?}\nReturn a typed value or an \
         `os_backend::Refusal` and let `wire` write the result."
    );
}

/// The adapters in `os/` say what the desktop said. Core words it.
#[test]
fn no_native_step_speaks_json() {
    let words = ["Content", "Value", "json"];
    let writers = offenders(|file, code| {
        file.contains("/src/os/") && words.iter().any(|word| names(code, word))
    });
    assert!(
        writers.is_empty(),
        "these steps word an answer: {writers:#?}"
    );
}

/// Every tool is one workflow in `engine/`, so no OS has its own.
#[test]
fn no_platform_has_tools_of_its_own() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    for platform in PLATFORM_CRATES {
        for tools in ["src/tools", "src/tools.rs"] {
            assert!(
                !crates.join(platform).join(tools).exists(),
                "{platform}/{tools}"
            );
        }
    }
}

/// A tree is worded by core's `accessibility` alone.
#[test]
fn no_platform_file_writes_the_text_of_a_tree() {
    let writers = offenders(|_, code| code.to_lowercase().contains("markdown"));
    assert!(writers.is_empty(), "these files render rows: {writers:#?}");
}

/// Which input goes out, in what order, and what holds the foreground
/// meanwhile is decided in `engine::act`. (That a platform crate can't call
/// `with_foreground` or `probe_and_burst` is up to their visibility.)
#[test]
fn no_native_step_runs_a_workflow() {
    let steps = [
        "aim(",
        "acquire_foreground(",
        "in_turn(",
        "bring_forward(",
        "control_press(",
        "control_scroll(",
        "control_key(",
        "control_insert_text(",
        "control_set_value(",
        "bg_pointer(",
        "bg_drag(",
        "bg_scroll(",
        "bg_key(",
        "bg_text(",
        "fg_pointer(",
        "fg_drag(",
        "fg_scroll(",
        "fg_key(",
        "fg_text(",
        "fg_menu(",
    ];
    let callers = offenders(|_, code| {
        let calls = |step: &&str| {
            [
                format!("self.{step}"),
                format!("os.{step}"),
                format!("Self::{step}"),
            ]
            .iter()
            .any(|call| code.contains(call.as_str()))
        };
        steps.iter().any(calls)
    });
    assert!(callers.is_empty(), "these files order steps: {callers:#?}");
}

/// The contract speaks of controls and windows. An OS puts its own words in
/// the detail of a refusal, and nowhere else.
#[test]
fn the_contract_knows_no_toolkit_and_no_accessibility_api() {
    for source in [
        include_str!("effect.rs"),
        include_str!("mod.rs"),
        include_str!("outcome.rs"),
        include_str!("perform.rs"),
        include_str!("reading.rs"),
        include_str!("refusal.rs"),
    ] {
        let source = production(source).to_lowercase();
        for word in [
            "a11y_",
            "atspi",
            "axuielement",
            "chromium",
            "electron",
            "msaa",
            "skylight",
            "uiautomation",
            "uinput",
            "wayland",
            "xaml",
        ] {
            assert!(!source.contains(word), "the contract names {word}");
        }
    }
}

/// The body of `pub trait name` in `source`.
fn trait_body<'a>(source: &'a str, name: &str) -> &'a str {
    let from = source.find(&format!("pub trait {name}")).unwrap();
    let body = &source[from..];
    &body[..body.find("\n}\n").unwrap()]
}

#[test]
fn the_contract_with_native_code_has_no_json_in_it() {
    let backend = production(include_str!("mod.rs"));
    let perform = production(include_str!("perform.rs"));
    let steps = [
        "Perform", "Clicks", "Hovers", "Drags", "Scrolls", "Keys", "Types", "Values", "Menus",
    ];
    let steps = steps.map(|name| (&perform, name));
    for (source, name) in steps.into_iter().chain([(&backend, "OsBackend")]) {
        let body = trait_body(source, name);
        for word in ["Value", "json", "ToolResult", "Content"] {
            assert!(!names(body, word), "{name} has a {word}");
        }
    }
}

/// What differs between desktops is declared in `OsCapabilities`.
#[test]
fn no_workflow_asks_which_os_it_runs_on() {
    let engine = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/engine");
    let mut files = Vec::new();
    collect(&engine, &mut files);
    for file in files.iter().filter(|file| !file.ends_with("tests.rs")) {
        let code = production(&std::fs::read_to_string(file).unwrap());
        assert!(!code.contains("Platform::"), "{}", file.display());
    }
}

#[test]
fn delivery_mode_is_defined_only_in_core() {
    for (file, code) in platform_sources() {
        let defines = code.lines().any(|line| {
            let mut words = line.split(|c: char| !c.is_alphanumeric() && c != '_');
            words.any(|word| word == "enum") && words.next() == Some("DeliveryMode")
        });
        assert!(!defines, "{file} defines its own DeliveryMode");
    }
}

#[test]
fn the_scan_skips_tests_and_comments_only() {
    let source = "\
// ToolResult in a comment
#[cfg(test)]
use a::ToolResult;
#[cfg(test)]
#[allow(dead_code)]
mod tests {
    fn f() -> ToolResult {
        g();
    }
}
struct MyToolResults;
impl A {
    #[cfg(test)]
    fn t() -> ToolResult {
        x();
    }
    fn kept() {}
}
";
    let code = production(source);
    assert!(!names(&code, "ToolResult"), "{code}");
    assert_eq!(
        code,
        "struct MyToolResults;\nimpl A {\n    fn kept() {}\n}\n"
    );
    for line in [
        "use a::{B, ToolResult};",
        "    let x = ToolResult::error(e);",
        "fn f() -> Result<(), ToolResult> {",
    ] {
        let after_a_test = format!("#[cfg(test)]\nmod tests {{\n    f();\n}}\n{line}\n");
        assert!(names(&production(&after_a_test), "ToolResult"), "{line}");
    }
}
