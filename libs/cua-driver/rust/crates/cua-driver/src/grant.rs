// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Local CLI workflow for restart-free, scopeable browser grants and live
//! revocation (`cua-driver grant ...` and `cua-driver revoke --grant ...`).
//!
//! Grant creation is strictly a local operator command and is never exposed as
//! an MCP tool. It always requires an interactive terminal (both stdin and
//! stderr must be a TTY) and daemon-enforced confirmation (macOS
//! LocalAuthentication via `coreautha`, or a daemon-issued single-use terminal
//! challenge when LocalAuthentication is unavailable). Revocation is
//! deny-only, unprompted, and works without a TTY.

use std::collections::BTreeSet;
use std::io::{IsTerminal as _, Write as _};
use std::time::Duration;

use cua_driver_core::authorization::{
    active_grants_from_status, launch_grant_cli_name, launch_grants_from_status,
    normalize_launch_grant, parse_grant_ttl, GrantScope, GrantSource, GrantStatus,
};
use cua_driver_core::browser::BrowserProduct;
use cua_driver_core::daemon::{
    request_authorization_status, send_request, send_request_with_timeout, DaemonRequest,
    ToolObservationOrigin,
};
use serde_json::{json, Map, Value};

use crate::cli::GrantSubcommand;

/// Wait long enough for a person to answer macOS Touch ID / password (120s)
/// plus daemon overhead.
const GRANT_CONFIRM_TIMEOUT: Duration = Duration::from_secs(150);
/// Wait for the initial challenge handshake (fast; may probe `LAContext::canEvaluatePolicy`).
const GRANT_CHALLENGE_TIMEOUT: Duration = Duration::from_secs(30);

/// Parse an optional list of `--browser` values for granting access.
///
/// `None` means all Chromium browsers. `Some(&[])` is rejected.
/// `"all"` cannot be combined with specific browser names.
pub fn parse_grant_scope(browsers: Option<&[String]>) -> Result<GrantScope, String> {
    let Some(browsers) = browsers else {
        return Ok(GrantScope::All);
    };
    if browsers.is_empty() {
        return Err("browser list cannot be empty".to_owned());
    }
    if browsers
        .iter()
        .any(|item| item.trim().eq_ignore_ascii_case("all"))
    {
        if browsers.len() > 1 {
            return Err(
                "'all' cannot be combined with specific browser names; omit --browser or pass --browser all alone"
                    .to_owned(),
            );
        }
        return Ok(GrantScope::All);
    }
    let mut products = BTreeSet::new();
    for raw in browsers {
        products.insert(BrowserProduct::from_cli_name(raw)?);
    }
    Ok(GrantScope::Products(products))
}

/// Parse an optional list of `--browser` values for revoking access.
///
/// `None` means revoke the entire grant. `Some(&[])` and `"all"` are rejected.
pub fn parse_revoke_browsers(
    browsers: Option<&[String]>,
) -> Result<Option<BTreeSet<BrowserProduct>>, String> {
    let Some(browsers) = browsers else {
        return Ok(None);
    };
    if browsers.is_empty() {
        return Err("browser list cannot be empty".to_owned());
    }
    let mut products = BTreeSet::new();
    for raw in browsers {
        products.insert(BrowserProduct::from_cli_name(raw)?);
    }
    Ok(Some(products))
}

/// Format a duration in seconds concisely for human display.
pub fn format_duration_secs(total_secs: u64) -> String {
    if total_secs == 0 {
        return "0s".to_owned();
    }
    let hours = total_secs / 3600;
    let minutes = (total_secs % 3600) / 60;
    let seconds = total_secs % 60;
    let mut parts = Vec::new();
    if hours > 0 {
        parts.push(format!("{hours}h"));
    }
    if minutes > 0 {
        parts.push(format!("{minutes}m"));
    }
    if seconds > 0 {
        parts.push(format!("{seconds}s"));
    }
    parts.join(" ")
}

/// Human-readable scope description.
pub fn format_scope(scope: &GrantScope) -> String {
    match scope {
        GrantScope::All => "all Chromium browsers".to_owned(),
        GrantScope::Products(products) => products
            .iter()
            .filter_map(BrowserProduct::cli_name)
            .collect::<Vec<_>>()
            .join(", "),
    }
}

/// Human-readable TTL description.
pub fn format_ttl(ttl: Option<Duration>) -> String {
    match ttl {
        None => "until daemon exit or revoke".to_owned(),
        Some(duration) => format!("in {}", format_duration_secs(duration.as_secs())),
    }
}

/// Reason string shown in macOS LocalAuthentication (`LAContext`).
#[cfg(target_os = "macos")]
pub fn format_local_auth_reason(grant: &str, scope: &GrantScope, ttl: Option<Duration>) -> String {
    let cli = launch_grant_cli_name(grant);
    let scope_text = format_scope(scope);
    let ttl_text = match ttl {
        None => "until daemon exit or revoke".to_owned(),
        Some(duration) => format!("for {}", format_duration_secs(duration.as_secs())),
    };
    format!(
        "grant Cua Driver {cli} access to existing logged-in browser profiles ({scope_text}, {ttl_text})"
    )
}

/// Format one [`GrantStatus`] entry as a single human-readable line.
pub fn format_grant_status_entry(entry: &GrantStatus) -> String {
    let cli = launch_grant_cli_name(&entry.grant);
    let scope = if entry.scope == "all" {
        "all".to_owned()
    } else if entry.products.is_empty() {
        entry.scope.clone()
    } else {
        entry.products.join(", ")
    };
    let source = match entry.source {
        GrantSource::Startup => "startup",
        GrantSource::Live => "live",
    };
    let expiry = match entry.expires_in_seconds {
        Some(secs) => format!("expires in {}", format_duration_secs(secs)),
        None => "no expiry".to_owned(),
    };
    format!("{cli} ({scope}, {source}, {expiry})")
}

/// Format active grants from an `authorization_status` payload, falling back
/// to legacy `launch_grants` when talking to an older daemon.
pub fn format_grants_for_status(status: &Value) -> Vec<String> {
    if let Some(entries) = active_grants_from_status(status) {
        return entries.iter().map(format_grant_status_entry).collect();
    }
    if let Some(grants) = launch_grants_from_status(status) {
        return grants
            .iter()
            .map(|grant| format!("{} (all, startup, no expiry)", launch_grant_cli_name(grant)))
            .collect();
    }
    Vec::new()
}

pub fn run_grant_cmd(subcommand: GrantSubcommand, socket_path: &str, json: bool) {
    match subcommand {
        GrantSubcommand::Status => run_grant_status(socket_path, json),
        GrantSubcommand::ExistingProfile { browsers, ttl } => {
            run_grant_existing_profile(socket_path, &browsers, ttl.as_deref(), json);
        }
        GrantSubcommand::Revoke { grant, browsers } => {
            run_revoke_grant(socket_path, &grant, &browsers, json);
        }
    }
}

fn run_grant_status(socket_path: &str, json_out: bool) {
    let status = match request_authorization_status(socket_path) {
        Ok(status) => status,
        Err(error) => {
            eprintln!("failed to query daemon grant status on {socket_path}: {error}");
            crate::cli::exit(1);
        }
    };
    if json_out {
        let payload = json!({
            "permission_mode": status.get("permission_mode").cloned().unwrap_or(Value::Null),
            "active_grants": status.get("active_grants").cloned().unwrap_or(Value::Null),
            "launch_grants": status.get("launch_grants").cloned().unwrap_or(Value::Null),
        });
        println!("{}", serde_json::to_string(&payload).unwrap());
        return;
    }
    let lines = format_grants_for_status(&status);
    if lines.is_empty() {
        println!("No active grants.");
    } else {
        for line in lines {
            println!("{line}");
        }
    }
}

/// Revoke a grant in whole or for specific browsers. Deny-only, unprompted,
/// and works without a TTY.
pub fn run_revoke_grant(socket_path: &str, grant: &str, browsers: &[String], json_out: bool) {
    let canonical = match normalize_launch_grant(grant) {
        Ok(canonical) => canonical,
        Err(error) => {
            eprintln!("cua-driver: {error}");
            crate::cli::exit(64);
        }
    };
    let parsed_browsers = match parse_revoke_browsers(if browsers.is_empty() {
        None
    } else {
        Some(browsers)
    }) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("cua-driver: {error}");
            crate::cli::exit(64);
        }
    };
    let mut args = Map::new();
    args.insert("grant".to_owned(), json!(canonical));
    if let Some(ref set) = parsed_browsers {
        let names: Vec<&str> = set.iter().filter_map(BrowserProduct::cli_name).collect();
        args.insert("browsers".to_owned(), json!(names));
    }
    let request = DaemonRequest {
        method: "revoke_authorization".to_owned(),
        name: None,
        args: Some(Value::Object(args)),
        session_id: None,
        observation_origin: Some(ToolObservationOrigin::Direct),
        client_kind: None,
    };
    match send_request(socket_path, &request) {
        Ok(response) if response.ok => {
            let result = response.result.unwrap_or_default();
            if json_out {
                println!("{}", serde_json::to_string(&result).unwrap());
                return;
            }
            let revoked = result["revoked"].as_u64().unwrap_or(0);
            let cli = launch_grant_cli_name(canonical);
            if revoked == 0 {
                println!("No active {cli} grant matched.");
            } else if let Some(set) = parsed_browsers {
                let names: Vec<&str> = set.iter().filter_map(BrowserProduct::cli_name).collect();
                println!("Revoked {cli} grant for {}.", names.join(", "));
            } else {
                println!("Revoked {cli} grant ({revoked} entry/entries).");
            }
        }
        Ok(response) => {
            eprintln!(
                "{}",
                response
                    .error
                    .unwrap_or_else(|| "grant revocation failed".to_owned())
            );
            crate::cli::exit(response.exit_code.unwrap_or(1));
        }
        Err(error) => {
            eprintln!("grant revocation failed: {error}");
            crate::cli::exit(1);
        }
    }
}

fn build_grant_args(
    browsers: &[String],
    ttl_raw: Option<&str>,
    challenge_id: Option<&str>,
    confirmation_code: Option<&str>,
) -> Value {
    let mut args = Map::new();
    args.insert("grant".to_owned(), json!("existing_profile"));
    if !browsers.is_empty() {
        args.insert("browsers".to_owned(), json!(browsers));
    }
    if let Some(ttl) = ttl_raw {
        args.insert("ttl".to_owned(), json!(ttl));
    }
    if let Some(id) = challenge_id {
        args.insert("challenge_id".to_owned(), json!(id));
    }
    if let Some(code) = confirmation_code {
        args.insert("confirmation_code".to_owned(), json!(code));
    }
    Value::Object(args)
}

fn run_grant_existing_profile(
    socket_path: &str,
    browsers: &[String],
    ttl_raw: Option<&str>,
    json_out: bool,
) {
    let scope = match parse_grant_scope(if browsers.is_empty() {
        None
    } else {
        Some(browsers)
    }) {
        Ok(scope) => scope,
        Err(error) => {
            eprintln!("cua-driver: {error}");
            crate::cli::exit(64);
        }
    };
    let ttl = match ttl_raw.map(parse_grant_ttl).transpose() {
        Ok(ttl) => ttl,
        Err(error) => {
            eprintln!("cua-driver: {error}");
            crate::cli::exit(64);
        }
    };

    if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
        eprintln!(
            "cua-driver grant requires an interactive terminal (stdin and stderr must be a TTY); \
             refusing non-interactive grant."
        );
        crate::cli::exit(1);
    }

    let challenge_req = DaemonRequest {
        method: "grant_challenge".to_owned(),
        name: None,
        args: Some(build_grant_args(browsers, ttl_raw, None, None)),
        session_id: None,
        observation_origin: Some(ToolObservationOrigin::Direct),
        client_kind: None,
    };
    let challenge_resp =
        match send_request_with_timeout(socket_path, &challenge_req, GRANT_CHALLENGE_TIMEOUT) {
            Ok(resp) if resp.ok => resp.result.unwrap_or_default(),
            Ok(resp) => {
                eprintln!(
                    "{}",
                    resp.error
                        .unwrap_or_else(|| "failed to start grant confirmation".to_owned())
                );
                crate::cli::exit(resp.exit_code.unwrap_or(1));
            }
            Err(error) => {
                eprintln!(
                    "failed to contact daemon on {socket_path}: {error}\n\
                     Start the daemon first (or pass --grant existing-profile when launching)."
                );
                crate::cli::exit(1);
            }
        };

    let scope_text = format_scope(&scope);
    let ttl_text = format_ttl(ttl);
    eprintln!("Grant:   existing-profile");
    eprintln!("Scope:   {scope_text}");
    eprintln!("Expires: {ttl_text}");

    let method = challenge_resp["method"].as_str().unwrap_or_default();
    let challenge_id = challenge_resp["challenge_id"].as_str().unwrap_or_default();
    if challenge_id.is_empty() {
        eprintln!("daemon returned an invalid grant challenge");
        crate::cli::exit(1);
    }

    match method {
        "local_authentication" => {
            eprintln!("Waiting for macOS Touch ID or password confirmation...");
            let auth_req = DaemonRequest {
                method: "grant_authorization".to_owned(),
                name: None,
                args: Some(build_grant_args(
                    browsers,
                    ttl_raw,
                    Some(challenge_id),
                    None,
                )),
                session_id: None,
                observation_origin: Some(ToolObservationOrigin::Direct),
                client_kind: None,
            };
            let result =
                match send_request_with_timeout(socket_path, &auth_req, GRANT_CONFIRM_TIMEOUT) {
                    Ok(resp) if resp.ok => resp.result.unwrap_or_default(),
                    Ok(resp) => {
                        eprintln!(
                            "{}",
                            resp.error
                                .unwrap_or_else(|| "grant confirmation failed".to_owned())
                        );
                        crate::cli::exit(resp.exit_code.unwrap_or(1));
                    }
                    Err(error) => {
                        eprintln!("grant confirmation failed: {error}");
                        crate::cli::exit(1);
                    }
                };
            if result["status"].as_str() == Some("challenge_required")
                && result["method"].as_str() == Some("tty_code")
            {
                if let Some(reason) = result["reason"].as_str() {
                    eprintln!(
                        "macOS authentication unavailable ({reason}); using terminal confirmation."
                    );
                } else {
                    eprintln!("macOS authentication unavailable; using terminal confirmation.");
                }
                complete_tty_challenge(socket_path, browsers, ttl_raw, &result, json_out);
            } else {
                finish_granted(&result, json_out);
            }
        }
        "tty_code" => {
            complete_tty_challenge(socket_path, browsers, ttl_raw, &challenge_resp, json_out);
        }
        other => {
            eprintln!("daemon returned unsupported confirmation method '{other}'");
            crate::cli::exit(1);
        }
    }
}

fn complete_tty_challenge(
    socket_path: &str,
    browsers: &[String],
    ttl_raw: Option<&str>,
    challenge: &Value,
    json_out: bool,
) {
    let challenge_id = challenge["challenge_id"].as_str().unwrap_or_default();
    let code = challenge["code"].as_str().unwrap_or_default();
    let expires = challenge["expires_in_seconds"].as_u64().unwrap_or(60);
    if challenge_id.is_empty() || code.is_empty() {
        eprintln!("daemon returned an incomplete terminal confirmation challenge");
        crate::cli::exit(1);
    }
    eprint!("Type {code} to confirm (expires in {expires}s): ");
    if let Err(error) = std::io::stderr().flush() {
        eprintln!("failed to flush confirmation prompt: {error}");
        crate::cli::exit(1);
    }
    let mut input = String::new();
    match std::io::stdin().read_line(&mut input) {
        Ok(0) => {
            eprintln!("\nGrant canceled (EOF).");
            crate::cli::exit(1);
        }
        Ok(_) => {}
        Err(error) => {
            eprintln!("\nFailed to read confirmation: {error}");
            crate::cli::exit(1);
        }
    }
    let auth_req = DaemonRequest {
        method: "grant_authorization".to_owned(),
        name: None,
        args: Some(build_grant_args(
            browsers,
            ttl_raw,
            Some(challenge_id),
            Some(input.trim()),
        )),
        session_id: None,
        observation_origin: Some(ToolObservationOrigin::Direct),
        client_kind: None,
    };
    match send_request_with_timeout(socket_path, &auth_req, GRANT_CHALLENGE_TIMEOUT) {
        Ok(resp) if resp.ok => {
            finish_granted(&resp.result.unwrap_or_default(), json_out);
        }
        Ok(resp) => {
            eprintln!(
                "{}",
                resp.error
                    .unwrap_or_else(|| "grant confirmation failed".to_owned())
            );
            crate::cli::exit(resp.exit_code.unwrap_or(1));
        }
        Err(error) => {
            eprintln!("grant confirmation failed: {error}");
            crate::cli::exit(1);
        }
    }
}

fn finish_granted(result: &Value, json_out: bool) {
    if json_out {
        println!("{}", serde_json::to_string(result).unwrap());
        return;
    }
    if let Ok(entry) = serde_json::from_value::<GrantStatus>(result["grant"].clone()) {
        println!("Granted: {}", format_grant_status_entry(&entry));
    } else {
        println!("Grant activated.");
    }
}
