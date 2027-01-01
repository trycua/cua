// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The docs compile lane selects this test by its historical target name.
//! Load the published JSON examples with the same parser as the driver.

use cua_driver_core::Policy;
use std::path::Path;

fn check_examples(path: &Path) -> usize {
    if path.is_dir() {
        return std::fs::read_dir(path)
            .unwrap()
            .map(|entry| check_examples(&entry.unwrap().path()))
            .sum();
    }
    if path.extension().is_none_or(|ext| ext != "mdx") {
        return 0;
    }
    let text = std::fs::read_to_string(path).unwrap();
    let mut checked = 0;
    for block in text.split("```json").skip(1) {
        let (header, contents) = block.split_once('\n').expect("fenced JSON");
        let (body, _) = contents.split_once("```").expect("closing JSON fence");
        // A typo in the rules key must not hide a tagged policy example.
        if header.contains("-policy\"") || body.contains("\"rules\"") {
            Policy::parse(body.trim())
                .unwrap_or_else(|e| panic!("{}: {e}\n{body}", path.display()));
            checked += 1;
        }
    }
    checked
}

#[test]
fn documented_policies_load() {
    let docs = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(5)
        .expect("repository root")
        .join("docs");
    // Source-only Nix checks omit the docs tree.
    if docs.is_dir() {
        let driver = docs.join("content/docs/cua-driver");
        assert!(
            check_examples(&driver) > 0,
            "no policies in {}",
            driver.display()
        );
    }
}
