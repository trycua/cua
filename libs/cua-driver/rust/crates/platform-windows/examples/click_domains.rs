// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Click the "Domains" hyperlink in Chrome via the daemon pipe.

#[cfg(windows)]
pub mod support;

#[cfg(windows)]
fn main() {
    let chrome_pid = 62156u64;
    let chrome_wid = 4464038u64;

    use serde_json::json;
    let mut client = support::Client::connect(8);
    client.call(
        "set_agent_cursor",
        json!({"session":"domains","enabled":true}),
    );
    let state = client.call(
        "get_window_state",
        json!({
            "session":"domains","pid":chrome_pid,"window_id":chrome_wid,"query":"Domains"
        }),
    );
    let state_resp = state["result"]["structuredContent"]["tree_markdown"]
        .as_str()
        .unwrap_or_else(|| support::text(&state));
    let query = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "Domains".to_owned());
    let needle = format!("\"{}\"", query);
    let candidates: Vec<(u64, String)> = state_resp
        .lines()
        .filter(|l| l.contains(&needle) && l.contains("- ["))
        .filter_map(|l| {
            let after_bracket = l.split("- [").nth(1)?;
            let n_str = after_bracket.split(']').next()?;
            let idx: u64 = n_str.parse().ok()?;
            Some((idx, l.to_owned()))
        })
        .collect();
    if candidates.is_empty() {
        eprintln!("No clickable element matching {needle}.");
        eprintln!("Tree dump (first 2000 chars):");
        eprintln!("{}", state_resp.chars().take(2000).collect::<String>());
        std::process::exit(1);
    }
    for (i, (idx, line)) in candidates.iter().enumerate() {
        println!("  candidate #{i}: [{idx}] {}", line.trim());
    }
    let (idx, _) = candidates[0];

    let token = state
        .pointer("/result/structuredContent/elements")
        .and_then(|elements| elements.as_array())
        .and_then(|elements| {
            elements
                .iter()
                .find(|element| element["element_index"] == idx)
        })
        .and_then(|element| element["element_token"].as_str())
        .expect("get_window_state reported no element_token");
    println!("Using element_token={token}");

    let click = client.call(
        "click",
        json!({
            "session":"domains","pid":chrome_pid,"window_id":chrome_wid,"element_token":token
        }),
    );
    println!("Click resp: {click}");
}

#[cfg(not(target_os = "windows"))]
fn main() {}
