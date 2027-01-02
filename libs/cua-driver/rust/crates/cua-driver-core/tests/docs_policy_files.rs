// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Every policy file the documentation shows loads through the driver's own
//! loader, so an example cannot drift from the format the driver accepts.

use cua_driver_core::HostPolicy;
use std::path::Path;

/// The `yaml` blocks of a page, as (first line, text).
fn yaml_blocks(page: &str) -> Vec<(usize, String)> {
    let mut blocks = Vec::new();
    let mut open = None;
    for (index, line) in page.lines().enumerate() {
        match &mut open {
            None if line.starts_with("```yaml") => open = Some((index + 2, String::new())),
            Some(_) if line.starts_with("```") => blocks.extend(open.take()),
            Some((_, text)) => {
                text.push_str(line);
                text.push('\n');
            }
            None => {}
        }
    }
    blocks
}

#[test]
fn documented_policy_files_load() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(5)
        .expect("repository root");
    for page in [
        "docs/content/docs/cua-driver/guides/permissions.mdx",
        "libs/cua-driver/README.md",
        "libs/cua-driver/rust/README.md",
    ] {
        // Nix tests a filtered source tree without the documentation.
        let Ok(text) = std::fs::read_to_string(root.join(page)) else {
            assert!(!root.join("docs/content").is_dir(), "missing {page}");
            continue;
        };
        let blocks = yaml_blocks(&text);
        assert!(!blocks.is_empty(), "{page} shows no policy file");
        for (line, block) in blocks {
            if let Err(error) = HostPolicy::parse(&block) {
                panic!("{page}:{line}: {error}");
            }
        }
    }
}
