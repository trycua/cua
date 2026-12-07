//! Windows console helpers start without a console window (#7641).
//!
//! The Spaces app (a GUI process) and the `cua` daemon it starts hidden have
//! no console. A console program they start without `CREATE_NO_WINDOW` gets a
//! console of its own, and Windows shows it (as a Windows Terminal window when
//! that is the default terminal), once per status check. This test reads the
//! `libs/cua` crate sources and fails on a `Command::new("<console program>")`
//! that is not started hidden: through a `no_window` helper, an explicit
//! `creation_flags`, or `cua-host`'s service `run`, which hides what it runs.
//! Commands run through a program variable go through the hiding helpers
//! (`host::run`, `cua_host::service::no_window`) instead.

use std::path::{Path, PathBuf};

/// Console programs the app and daemon start on Windows.
const CONSOLE_PROGRAMS: &[&str] = &[
    "cmd",
    "hostname",
    "netsh",
    "nvidia-smi",
    "powershell",
    "pwsh",
    "reg",
    "sc",
    "schtasks",
    "taskkill",
    "tasklist",
    "where",
    "whoami",
    "wmic",
    "wsl",
];

/// Not host processes: a command line for a Windows guest's shell.
const EXEMPT: &[&str] = &["cua-spaces/src/exec.rs"];

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if path.is_dir() {
            if !matches!(name.as_ref(), "tests" | "target" | "examples" | "benches") {
                sources(&path, out);
            }
        } else if name.ends_with(".rs") && !name.ends_with("tests.rs") && name != "build.rs" {
            out.push(path);
        }
    }
}

/// `text` without its `#[cfg(test)] mod name { ... }` blocks.
fn without_test_modules(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("#[cfg(test)]") {
        let after = &rest[at + "#[cfg(test)]".len()..];
        let trimmed = after.trim_start();
        let is_mod = trimmed.starts_with("mod ") && {
            let head = trimmed.split(['{', ';']).next().unwrap_or("");
            trimmed[head.len()..].starts_with('{')
        };
        out.push_str(&rest[..at]);
        if !is_mod {
            out.push_str("#[cfg(test)]");
            rest = after;
            continue;
        }
        let open = rest.len() - trimmed.len() + trimmed.find('{').unwrap_or(0);
        let mut depth = 0usize;
        let mut end = rest.len();
        for (i, c) in rest[open..].char_indices() {
            match c {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = open + i + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// The `Command::new("<console program>")` calls in `text` that start a
/// window, as `(line, program)`.
fn unhidden(rel: &str, text: &str) -> Vec<(usize, String)> {
    let mut found = Vec::new();
    for program in CONSOLE_PROGRAMS {
        for name in [program.to_string(), format!("{program}.exe")] {
            let needle = format!("Command::new(\"{name}\")");
            for (at, _) in text.match_indices(&needle) {
                let line_start = text[..at].rfind('\n').map_or(0, |i| i + 1);
                let before = &text[line_start..at];
                let after = &text[at..];
                // Up to the call that starts the process.
                let until = ["output()", "status()", "spawn()"]
                    .iter()
                    .filter_map(|c| after.find(c))
                    .min()
                    .unwrap_or(after.len().min(600));
                let builder = &after[..until];
                let hidden = before.contains("no_window")
                    || builder.contains("no_window")
                    || builder.contains("creation_flags")
                    || (rel == "cua-host/src/service.rs" && before.contains("run("));
                if !hidden {
                    found.push((text[..at].lines().count(), name.clone()));
                }
            }
        }
    }
    found
}

#[test]
fn windows_console_helpers_start_without_a_window() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir");
    let mut files = Vec::new();
    sources(crates, &mut files);
    assert!(
        files.len() > 100,
        "found only {} sources under {}",
        files.len(),
        crates.display()
    );
    let mut bad = Vec::new();
    for file in files {
        let rel = file
            .strip_prefix(crates)
            .unwrap_or(&file)
            .to_string_lossy()
            .replace('\\', "/");
        if EXEMPT.contains(&rel.as_str()) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        for (line, program) in unhidden(&rel, &without_test_modules(&text)) {
            bad.push(format!("{rel}:{line}: {program}"));
        }
    }
    assert!(
        bad.is_empty(),
        "console programs started without CREATE_NO_WINDOW open a window on Windows \
         (#7641); start them through a `no_window` helper:\n{}",
        bad.join("\n")
    );
}

#[test]
fn the_guard_sees_an_unhidden_helper_and_passes_a_hidden_one() {
    let shown = "fn f() {\n    let o = std::process::Command::new(\"schtasks\")\n        .args([\"/Query\"])\n        .output();\n}\n";
    assert_eq!(unhidden("x.rs", shown), vec![(2, "schtasks".to_string())]);
    let hidden = "fn f() {\n    let o = no_window(&mut Command::new(\"schtasks\")).output();\n}\n";
    assert!(unhidden("x.rs", hidden).is_empty());
    let bound = "let mut c = Command::new(\"powershell.exe\");\nc.creation_flags(0x0800_0000);\nc.output();\n";
    assert!(unhidden("x.rs", bound).is_empty());
    let in_tests = "fn a() {}\n#[cfg(test)]\nmod tests {\n    fn b() { Command::new(\"cmd\").spawn(); }\n}\nfn c() {}\n";
    assert_eq!(without_test_modules(in_tests), "fn a() {}\n\nfn c() {}\n");
}
