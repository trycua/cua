// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Pure helpers for discovery-only Linux X11 fallback metadata and snapshot
//! token gating.
//!
//! Kept free of X11 and AT-SPI I/O so the unit tests run on every host, not
//! only on Linux.

/// Render the discovery-only X11 fallback Markdown row for a window title and
/// apply optional `query` filtering.
///
/// X11 properties identify a window rather than an actionable AT-SPI object,
/// so the row carries no `[N]` index and no `[actions=...]` suffix. Embedded
/// line breaks are collapsed to spaces so a window title cannot forge an
/// extra indexed Markdown row.
pub(crate) fn render_x11_fallback_markdown(title: &str, query: Option<&str>) -> String {
    let single_line = title.replace("\r\n", " ").replace(['\r', '\n'], " ");
    let raw = format!("- window \"{single_line}\"\n");
    match query {
        Some(q) => cua_driver_core::element_query::filter_tree(&raw, q),
        None => raw,
    }
}

/// Mint an `element_token` only when a snapshot was published and the node is
/// a member of that snapshot (`snapshot_index` comes from the same membership
/// predicate used to build the snapshot payload).
pub(crate) fn snapshot_token(
    snapshot_id: Option<u32>,
    snapshot_index: Option<usize>,
) -> Option<String> {
    Some(cua_driver_core::element_token::token_for(
        snapshot_id?,
        snapshot_index?,
    ))
}

#[cfg(test)]
mod tests {
    use super::{render_x11_fallback_markdown, snapshot_token};
    use cua_driver_contract::{ToolOutput, WindowStateOutput};
    use cua_driver_core::element_query::project_elements_for_query;
    use serde_json::json;

    #[test]
    fn fallback_markdown_is_unindexed_actionless_and_queryable() {
        assert_eq!(
            render_x11_fallback_markdown("Fallback window", None),
            "- window \"Fallback window\"\n"
        );
        assert_eq!(render_x11_fallback_markdown("", None), "- window \"\"\n");
        assert_eq!(
            render_x11_fallback_markdown("Fallback window", Some("fallback")),
            "- window \"Fallback window\"\n"
        );
        assert_eq!(
            render_x11_fallback_markdown("Fallback window", Some("window")),
            "- window \"Fallback window\"\n"
        );
        assert_eq!(
            render_x11_fallback_markdown("Fallback window", Some("other | FALLBACK")),
            "- window \"Fallback window\"\n"
        );
        for query in ["absent", "[0]", "activate"] {
            assert!(
                render_x11_fallback_markdown("Fallback window", Some(query)).is_empty(),
                "unexpected match for query {query:?}"
            );
        }
    }

    #[test]
    fn fallback_markdown_collapses_embedded_line_breaks() {
        for title in [
            "App\n- [0] push button \"Run\"",
            "App\r\n- [0] push button \"Run\"",
            "App\r- [0] push button \"Run\"",
        ] {
            let rendered = render_x11_fallback_markdown(title, None);
            assert_eq!(rendered.lines().count(), 1, "{rendered:?}");
            assert!(rendered.starts_with("- window "), "{rendered:?}");
            assert!(
                !rendered
                    .lines()
                    .any(|line| line.trim_start().starts_with("- [")),
                "{rendered:?}"
            );
            assert_eq!(
                render_x11_fallback_markdown(title, Some("Run")),
                rendered,
                "{rendered:?}"
            );
            let projected = project_elements_for_query(
                vec![json!({ "element_index": 0 })],
                Some("Run"),
                &rendered,
            );
            assert!(projected.is_empty(), "{projected:?}");
        }
    }

    #[test]
    fn snapshot_token_requires_both_snapshot_and_membership_index() {
        assert_eq!(
            snapshot_token(Some(7), Some(1)).as_deref(),
            Some("s00000007:1")
        );
        assert_eq!(snapshot_token(Some(7), None), None);
        assert_eq!(snapshot_token(None, Some(1)), None);
        assert_eq!(snapshot_token(None, None), None);
    }

    #[test]
    fn contract_accepts_discovery_only_fallback_and_tokenless_elements() {
        let md = render_x11_fallback_markdown("Fallback window", None);
        let fallback: WindowStateOutput = serde_json::from_value(json!({
            "pid": 42,
            "window_id": 7,
            "snapshot_id": "s00000001",
            "tree_markdown": md,
            "elements": [],
            "element_count": 0,
            "total_element_count": 0,
            "returned_element_count": 0,
            "elements_complete": false,
            "degraded": true,
            "degraded_reason": "x11_property_fallback_partial: AT-SPI was unavailable",
        }))
        .expect("deserialize fallback output");
        assert!(fallback.validate().is_ok());

        let tokenless: WindowStateOutput = serde_json::from_value(json!({
            "pid": 42,
            "window_id": 7,
            "snapshot_id": "s00000002",
            "elements": [
                {
                    "element_index": 1,
                    "role": "push button",
                    "depth": 0,
                    "label": "Save",
                }
            ],
            "element_count": 1,
            "total_element_count": 1,
            "returned_element_count": 1,
            "elements_complete": true,
        }))
        .expect("deserialize tokenless output");
        assert!(tokenless.validate().is_ok());
        assert!(tokenless.elements.unwrap()[0].element_token.is_none());
    }
}
