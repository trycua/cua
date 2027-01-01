// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! All published JSON policy examples must pass the same parser used by the driver.

use std::path::{Path, PathBuf};

use cua_driver_core::Policy;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(5)
        .expect("repository root")
        .to_path_buf()
}

fn collect_mdx(dir: &Path, files: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.map(|entry| entry.unwrap().path()).collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_mdx(&path, files);
        } else if path.extension().is_some_and(|ext| ext == "mdx") {
            files.push(path);
        }
    }
}

#[test]
fn documented_policies_load() {
    let docs = repo_root().join("docs/content/docs/cua-driver");
    if !docs.is_dir() {
        return;
    } // Source-only Nix checks omit the docs tree.
    let mut files = Vec::new();
    collect_mdx(&docs, &mut files);
    let mut checked = 0;
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        for block in text.split("```json").skip(1) {
            let (_, contents) = block.split_once('\n').expect("fenced JSON");
            let body = contents.split("```").next().unwrap();
            if body.contains("\"rules\"") {
                Policy::parse(body.trim())
                    .unwrap_or_else(|e| panic!("{}: {e}\n{body}", file.display()));
                checked += 1;
            }
        }
    }
    assert!(checked > 0, "no policy examples in {}", docs.display());
}
