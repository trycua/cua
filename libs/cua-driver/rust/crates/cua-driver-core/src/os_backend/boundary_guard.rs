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

#[test]
fn no_platform_file_builds_a_tool_result() {
    let mut users = platform_sources();
    users.retain(|(_, code)| names(code, "ToolResult"));
    let users: Vec<_> = users.into_iter().map(|(file, _)| file).collect();
    assert!(
        users.is_empty(),
        "these files build a ToolResult: {users:#?}\nReturn a typed value or an \
         `os_backend::Refusal` and let core write the result."
    );
}

/// The adapters in `os/` say what the desktop said. Core words it.
#[test]
fn no_native_step_writes_an_answer() {
    let mut writers = Vec::new();
    for (file, code) in platform_sources() {
        let step = file.contains("/src/os/");
        let words = ["Answer", "Content", "Value", "json"];
        if step && words.iter().any(|word| names(&code, word)) {
            writers.push(file);
        }
    }
    assert!(
        writers.is_empty(),
        "these steps word an answer: {writers:#?}"
    );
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
