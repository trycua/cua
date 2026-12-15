// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The equality shortcut must not change the public response, revision/focus
//! publication, or fallback decisions. Includes a byte-level shadow read:
//! a leading blank line is ignored by parse_rows, but bypasses exact equality.

use cua_driver_core::protocol::Content;
use cua_driver_core::window_state_view::{apply, ViewContext, ViewKey, ViewOptions};
use serde_json::{json, Value};

// apply's bounded baseline store is process-global. Keep this binary's
// multi-read scenarios together so parallel cases cannot evict each other.
static SCENARIO: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn view(window: u64) -> ViewContext<'static> {
    ViewContext {
        pid: 9742,
        window_id: window,
        key: ViewKey {
            query: None,
            max_elements: 250,
            max_depth: Some(25),
        },
        focus_probe: None,
    }
}

fn read(md: &str, sid: &str, options: Value, context: &ViewContext<'_>, truncated: bool) -> Value {
    let mut structured = json!({
        "snapshot_id": sid,
        "tree_markdown": md,
        "elements": [{"element_index": 0, "element_token": format!("{sid}:0"), "role": "AXButton"}],
        "observations": [{"role": "AXStaticText", "label": "hint"}],
        "truncated": truncated,
        "truncation_reason": if truncated { "node_budget" } else { "" },
        "nodes_pending": if truncated { 40 } else { 0 },
    });
    let mut content = vec![Content::text(format!(
        "window_id={} elements=1\n\n{md}",
        context.window_id
    ))];
    apply(
        &ViewOptions::from_args(&options).unwrap(),
        context,
        &mut content,
        &mut structured,
    );
    json!({"content": content, "structured": structured})
}

#[test]
fn exact_equality_matches_the_row_diff_across_response_formats() {
    let _scenario = SCENARIO.lock().unwrap();
    let mut sequence = 0u64;
    for md in [
        "",
        "- [0] AXButton \"Save\" [id=save actions=[press]]",
        "- [0] AXButton \"Save\" [id=save]\n  - AXStaticText = \"hint\"\n",
        "- [0] AXButton \"保存 😀\" [id=save actions=[first\nsecond]]\n",
        "- [0] Button \"Save\" @(10,-20) 80x40\n",
    ] {
        for format in ["markdown", "elements", "both"] {
            for truncated in [false, true] {
                sequence += 1;
                let context = view(sequence);
                let baseline = format!("sref-{sequence}");
                let current = format!("snew-{sequence}");
                read(md, &baseline, json!({}), &context, truncated);
                let options = json!({"since": baseline, "tree_format": format});
                let exact = read(md, &current, options.clone(), &context, truncated);
                // Replace only the stored baseline with row-equivalent text,
                // then restore the current revision's raw rows. The second
                // read uses the original parser/LCS path, not exact equality.
                read(
                    &format!("\n{md}"),
                    &baseline,
                    json!({}),
                    &context,
                    truncated,
                );
                read(
                    md,
                    &current,
                    json!({"full_output": true}),
                    &context,
                    truncated,
                );
                let slow = read(md, &current, options, &context, truncated);
                // Revisions are wall-clock state and differ across the setup
                // reads; compare the wire after substituting only that value.
                let mut exact = exact;
                let before = exact["structured"]["ui_tree_revision"].as_u64().unwrap();
                let after = slow["structured"]["ui_tree_revision"].as_u64().unwrap();
                exact["structured"]["ui_tree_revision"] = json!(after);
                for part in exact["content"].as_array_mut().unwrap() {
                    if let Some(text) = part.get_mut("text") {
                        *text = json!(text.as_str().unwrap().replace(
                            &format!("ui_tree_revision={before}"),
                            &format!("ui_tree_revision={after}")
                        ));
                    }
                }
                assert_eq!(
                    exact, slow,
                    "markdown={md:?}, format={format}, truncated={truncated}"
                );
            }
        }
    }
}

#[test]
fn equality_cannot_bypass_baseline_scope_or_publication_checks() {
    let _scenario = SCENARIO.lock().unwrap();
    let md = "- [0] AXButton \"Save\"";
    let original = view(1001);
    read(md, "sscope-old", json!({}), &original, false);
    let other = read(
        md,
        "sscope-new",
        json!({"since": "sscope-old"}),
        &view(1002),
        false,
    );
    assert_eq!(other["structured"]["since_status"], "other_window");
    let mut changed_view = view(1001);
    changed_view.key.max_elements = 251;
    let changed = read(
        md,
        "sscope-view",
        json!({"since": "sscope-old"}),
        &changed_view,
        false,
    );
    assert_eq!(changed["structured"]["since_status"], "view_changed");
    let unknown = read(
        md,
        "sscope-unknown",
        json!({"since": "not-a-baseline"}),
        &original,
        false,
    );
    assert_eq!(unknown["structured"]["since_status"], "unknown_snapshot");
}

#[test]
fn small_value_changes_still_use_the_full_diff() {
    let _scenario = SCENARIO.lock().unwrap();
    let mut old = String::new();
    for row in 0..20 {
        old.push_str(&format!(
            "- [{row}] AXTextField \"Field {row}\" = \"old\" [id=field{row}]\n"
        ));
    }
    let new = old.replace("\"Field 10\" = \"old\"", "\"Field 10\" = \"new\"");
    let context = view(1003);
    read(&old, "svalue-old", json!({}), &context, false);
    let changed = read(
        &new,
        "svalue-new",
        json!({"since": "latest"}),
        &context,
        false,
    );
    assert_eq!(changed["structured"]["since_status"], "diff");
    assert_eq!(
        changed["structured"]["diff_counts"],
        json!({"added": 0, "changed": 1, "removed": 0})
    );
    assert!(changed["structured"]["tree_diff"]
        .as_str()
        .unwrap()
        .contains("~ [10]"));
}
