// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Read a compact renderer result and encode the selected tab’s viewport.

use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use cua_driver_core::{browser::view_params, image_utils::CapturedImage};
use std::collections::HashSet;

const OUTPUT_LIMIT: usize = 8_000;

pub(super) struct LastView {
    tab: String,
    url: String,
    nav_epoch: Option<u64>,
    lines: Vec<String>,
}

pub(super) fn render_value(value: &Value, limit: usize) -> String {
    match value.as_str() {
        Some(text) => truncate(text, limit),
        None => truncate(&value.to_string(), limit),
    }
}

fn truncate(text: &str, max: usize) -> String {
    if let Some((end, _)) = text.char_indices().nth(max) {
        format!("{}…", &text[..end])
    } else {
        text.to_owned()
    }
}

fn compact_delta(prev: &[String], next: &[String]) -> Option<String> {
    if prev == next {
        return Some("(no page changes)".into());
    }
    // Preserve multiplicity and order, including repeated lines. A broad
    // change (e.g. a scroll) is cheaper and clearer as a new view.
    let prefix = prev.iter().zip(next).take_while(|(a, b)| a == b).count();
    let old = &prev[prefix..];
    let new = &next[prefix..];
    let suffix = old
        .iter()
        .rev()
        .zip(new.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let old = &old[..old.len() - suffix];
    let new = &new[..new.len() - suffix];
    // Two counters or states may change on opposite sides of a long,
    // unchanged section. Skip equal rows when positions still line up.
    let (removed, added): (Vec<_>, Vec<_>) = if old.len() == new.len() {
        old.iter().zip(new).filter(|(a, b)| a != b).unzip()
    } else {
        (old.iter().collect(), new.iter().collect())
    };
    let mut delta = format!("[delta -{} +{}]", removed.len(), added.len());
    for (sign, lines) in [('-', removed), ('+', added)] {
        for line in lines {
            delta.push_str(&format!("\n{sign} {line}"));
        }
    }
    (delta.len() < next.iter().map(|s| s.len() + 1).sum()).then_some(delta)
}

fn render_body(view: LastView, last: &mut Option<LastView>, query: Option<&str>) -> String {
    if let Some(q) = query {
        return if view.lines.is_empty() {
            format!("No matches for {q:?}")
        } else {
            view.lines.join("\n")
        };
    }
    let body = last
        .as_ref()
        .filter(|prior| {
            prior.tab == view.tab && prior.url == view.url && prior.nav_epoch == view.nav_epoch
        })
        .and_then(|prior| compact_delta(&prior.lines, &view.lines))
        .unwrap_or_else(|| view.lines.join("\n"));
    *last = Some(view);
    body
}

fn ax_lines(ax: &Value, query: Option<&str>) -> Vec<String> {
    let terms: Vec<_> = query
        .unwrap_or_default()
        .split('|')
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_lowercase)
        .collect();
    let mut seen = HashSet::new();
    let mut remaining: usize = 5_000;
    let mut lines = Vec::new();
    for node in ax["nodes"].as_array().into_iter().flatten() {
        let role = node["role"]["value"].as_str().unwrap_or_default();
        let name = node["name"]["value"].as_str().unwrap_or_default().trim();
        if node["ignored"] == true
            || matches!(role, "" | "InlineTextBox")
            || name.is_empty()
            || !seen.insert((role, name))
        {
            continue;
        }
        let text = name.split_whitespace().collect::<Vec<_>>().join(" ");
        if !terms.is_empty() {
            let hay = format!("{role} {text}").to_lowercase();
            if !terms.iter().any(|term| hay.contains(term)) {
                continue;
            }
        }
        let line = format!("{role} {}", truncate(&text, 200));
        remaining = remaining.saturating_sub(line.len() + 1);
        lines.push(line);
        if remaining == 0 || lines.len() == 80 {
            break;
        }
    }
    lines
}

impl Host<'_> {
    pub(super) async fn cdp_receipt(&self, method: &str, params: Value) -> Result<Value> {
        let mut args = self.binding()?.args()?;
        args["method"] = json!(method);
        args["params"] = params;
        args["delivery_mode"] = json!(self.delivery());
        let (data, _) = self.page_call("browser_cdp", args).await?;
        Ok(data)
    }

    async fn internal_view_receipt(&self, query: Option<&str>) -> Result<Value> {
        let mut args = self.binding()?.args()?;
        args["method"] = json!("Runtime.evaluate");
        args["params"] = view_params(query);
        args["delivery_mode"] = json!(self.delivery());
        let (data, _) = self.internal_view_call(args).await?;
        Ok(data)
    }

    fn tab_header(&self) -> Result<String> {
        let binding = self.binding()?;
        let mut parts = vec![format!("*{}", binding.tab_id)];
        for tab in binding
            .tabs
            .iter()
            .filter(|t| t.id != binding.tab_id)
            .take(11)
        {
            parts.push(format!(
                "{} {} {}",
                tab.id,
                truncate(&tab.title, 40),
                truncate(&tab.url, 70)
            ));
        }
        if binding.tabs.len() > parts.len() {
            parts.push(format!("+{} more", binding.tabs.len() - parts.len()));
        }
        Ok(format!("Tabs: {}", parts.join(" | ")))
    }

    pub(super) async fn observe(&mut self, query: Option<&str>) -> Result<String> {
        let mut header = self.tab_header()?;
        let binding = self.binding()?;
        let tab = binding.tab()?;
        let eval = timeout(Duration::from_secs(5), self.internal_view_receipt(query)).await;
        let receipt = match &eval {
            Ok(Ok(r)) => r,
            _ => &Value::Null,
        };
        let value = &receipt["result"]["result"]["value"];
        let url = value["url"].as_str().unwrap_or(&tab.url);
        let title = value["title"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(&tab.title);
        header.push_str(&format!(
            "\nURL: {}\nTitle: {}",
            truncate(url, 800),
            truncate(title, 140)
        ));
        if let Some([y, height, width, vh]) = value["scroll"].as_array().map(Vec::as_slice) {
            header.push_str(&format!("\nScroll: {y}/{height} ({width}x{vh})"));
        }
        if let Some(focus) = value["focused"].as_str().filter(|s| !s.is_empty()) {
            header.push_str(&format!(" | Focused: {}", truncate(focus, 120)));
        }
        if eval.is_err() || receipt["interrupted_by_navigation"] == true {
            // A busy renderer cannot service a second, much larger AX read
            // either. Leave history untouched and expose the committed URL.
            return Ok(format!(
                "{header}\nPage still loading. Observe again with {{}}."
            ));
        }
        if let Ok(Err(error)) = &eval {
            if error_code(error) == Some("browser_action_unavailable") {
                return Ok(format!("{header}\n{error}"));
            }
            if is_observe_blocking_error(error) {
                bail!("{header} {error}");
            }
        }
        let mut lines = Vec::new();
        let controls = value["controls"].as_array().map_or(&[][..], Vec::as_slice);
        lines.extend(controls.iter().filter_map(Value::as_str).map(str::to_owned));
        let total = value["total"].as_u64().unwrap_or_default() as usize;
        if total > controls.len() {
            lines.push(format!(
                "… {} more controls (narrow with query)",
                total - controls.len()
            ));
        }
        let mut text = value["text"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .peekable();
        if text.peek().is_some() {
            lines.push("Text:".into());
            lines.extend(text.map(str::to_owned));
        }
        let html = matches!(
            value["type"].as_str(),
            Some("text/html" | "application/xhtml+xml")
        );
        if !html || (query.is_none() && lines.is_empty() && url != "about:blank") {
            header.push_str("\nAccessibility:");
            match timeout(
                Duration::from_millis(1800),
                self.cdp_receipt("Accessibility.getFullAXTree", json!({})),
            )
            .await
            {
                Ok(Ok(ax)) => {
                    let tree = ax.get("pdf_viewer").unwrap_or(&ax["result"]);
                    lines = ax_lines(tree, query);
                }
                Ok(Err(error))
                    if error
                        .to_string()
                        .contains("Frame with the given frameId is not found") => {}
                Ok(Err(error)) => bail!("{header} {error}"),
                Err(_) => bail!("{header} page still loading. Retry the observation."),
            }
        }
        if query.is_none() && lines.is_empty() {
            lines.push("(no page text yet)".into());
        }
        let view = LastView {
            tab: tab.id.clone(),
            url: url.into(),
            nav_epoch: receipt["nav_epoch"].as_u64(),
            lines,
        };
        let binding = self.live.browser.attached_mut()?;
        if binding
            .last_view
            .as_ref()
            .is_some_and(|old| old.url != view.url)
        {
            binding.last_view = None;
        }
        let body = render_body(view, &mut binding.last_view, query);
        Ok(truncate(&format!("{header}\n{body}"), OUTPUT_LIMIT))
    }

    pub(super) async fn capture_image(&self, capture: Capture) -> Result<Value> {
        let mut reply = self
            .cdp_receipt(
                "Page.captureScreenshot",
                json!({
                    "format":"png", "fromSurface":true, "captureBeyondViewport":false
                }),
            )
            .await?;
        let data = reply["result"]["data"].take();
        tokio::task::spawn_blocking(move || {
            let encoded = data.as_str().context("No tab image")?;
            const LIMIT: usize = 16 * 1024 * 1024;
            ensure!(encoded.len() <= LIMIT * 2, "Oversized tab image");
            let png = STANDARD.decode(encoded)?;
            ensure!(png.len() <= LIMIT, "Oversized tab image");
            let (bytes, width, height) =
                CapturedImage::Png(png).encode(capture.max_dim, capture.encoding)?;
            ensure!(width > 0 && height > 0, "Empty tab image");
            let data = STANDARD.encode(bytes);
            ensure!(
                data.len() <= crate::live::MAX_FRAME_BYTES,
                "Oversized tab image"
            );
            Ok(json!({"type":"image","mimeType":capture.encoding.mime_type(),"data":data}))
        })
        .await?
    }
}

fn is_observe_blocking_error(error: &anyhow::Error) -> bool {
    match error_code(error) {
        Some(code) if code.starts_with("authorization_") => true,
        Some(
            "bounded_resource_outside_manifest"
            | "browser_origin_outside_scope"
            | "permission_denied",
        ) => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observe_treats_authorization_refusals_as_blocking() {
        for code in [
            "authorization_required",
            "authorization_declined",
            "authorization_canceled",
            "authorization_expired",
            "bounded_resource_outside_manifest",
            "browser_origin_outside_scope",
            "permission_denied",
        ] {
            assert!(
                is_observe_blocking_error(&binding::refusal(code, "blocked")),
                "{code}"
            );
        }
        for code in ["browser_action_unavailable", "command_failed"] {
            assert!(
                !is_observe_blocking_error(&binding::refusal(code, "non-blocking")),
                "{code}"
            );
        }
        assert!(!is_observe_blocking_error(&anyhow::anyhow!("plain")));
    }

    fn view(tab: &str, url: &str, lines: &[&str]) -> LastView {
        LastView {
            tab: tab.into(),
            url: url.into(),
            nav_epoch: Some(1),
            lines: lines.iter().map(|s| (*s).into()).collect(),
        }
    }

    #[test]
    fn deltas_only_compare_full_views_of_the_same_tab_and_url() {
        let mut last = None;
        let initial = || {
            view(
                "t1",
                "a",
                &["unchanged long first line", "old", "old", "unchanged last"],
            )
        };
        assert!(render_body(initial(), &mut last, None).contains("first line"));
        assert!(render_body(initial(), &mut last, None).contains("no page changes"));
        assert!(
            render_body(view("t1", "a", &[]), &mut last, Some("unrelated")).contains("No matches")
        );
        let changed = view(
            "t1",
            "a",
            &["unchanged long first line", "new", "old", "unchanged last"],
        );
        assert_eq!(
            render_body(changed, &mut last, None),
            "[delta -1 +1]\n- old\n+ new"
        );
        for (tab, url) in [("t2", "a"), ("t2", "b")] {
            assert_eq!(
                render_body(view(tab, url, &["old"]), &mut last, None),
                "old"
            );
        }
        assert_eq!(truncate("a🙌b", 2), "a🙌…");
    }

    #[test]
    fn a_new_document_at_the_same_url_starts_a_fresh_view() {
        let first = view("t1", "https://fixture.test/", &["ready"]);
        let mut last = Some(first);
        let mut next = view("t1", "https://fixture.test/", &["ready"]);
        next.nav_epoch = Some(2);
        assert_eq!(render_body(next, &mut last, None), "ready");
    }

    #[test]
    fn delta_omits_unchanged_rows_between_separate_updates() {
        let middle = "unchanged control with a long label and coordinates";
        let old = view("t1", "a", &["a", middle, "b"]);
        let new = view("t1", "a", &["c", middle, "d"]);
        assert_eq!(
            compact_delta(&old.lines, &new.lines).unwrap(),
            "[delta -2 +2]\n- a\n- b\n+ c\n+ d"
        );
    }

    #[test]
    fn ax_text_skips_duplicates_and_hidden_nodes_and_searches_before_clipping() {
        let ax = json!({"nodes":[
            {"role":{"value":"RootWebArea"},"name":{"value":"2022 Form 8843"}},
            {"role":{"value":"StaticText"},"name":{"value":"Café"}},
            {"role":{"value":"StaticText"},"name":{"value":"Café"}},
            {"role":{"value":"InlineTextBox"},"name":{"value":"Café"}},
            {"ignored":true,"role":{"value":"link"},"name":{"value":"hidden"}}
        ]});
        assert_eq!(ax_lines(&ax, Some("absent | CAFÉ")), ["StaticText Café"]);
        assert_eq!(ax_lines(&ax, None).len(), 2);
    }
}
