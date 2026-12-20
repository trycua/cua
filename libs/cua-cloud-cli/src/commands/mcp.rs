// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua mcp` stdio-to-Streamable-HTTP bridge for `/mcp` and client config printer.

use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use reqwest::Client;
use reqwest::header::{ACCEPT, CONTENT_TYPE};
use serde_json::json;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, BufReader};
use tokio::sync::RwLock;
use url::Url;

use crate::auth::{AuthSource, resolve_bearer};
use crate::cli::McpArgs;
use crate::client::SseParser;
use crate::commands::RuntimeContext;
use crate::error::{CliError, Result, exit_code};
use crate::plugin::legacy_mcp_hint;

const MCP_SESSION_HEADER: &str = "mcp-session-id";
const MAX_JSONRPC_LINE_BYTES: usize = 65_536;

pub async fn run(ctx: &RuntimeContext, args: &McpArgs) -> Result<i32> {
    if args.permissions.is_some() || args.sandbox.is_some() || args.member.is_some() {
        return Err(CliError::InvalidArg(legacy_mcp_hint().to_string()));
    }
    if args.mode.as_deref() == Some("driver") && args.env.is_none() {
        return Err(CliError::InvalidArg(
            "--mode driver requires --env <ref>".to_string(),
        ));
    }

    if let Some(client_kind) = &args.print_config {
        let snippet = render_client_config(client_kind, ctx.effective_org(), ctx.staging, args)?;
        println!("{snippet}");
        return Ok(exit_code::OK);
    }

    let endpoint = build_mcp_url(&ctx.api_base()?, args)?;
    let http = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(15))
        .user_agent(format!("cua/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| CliError::Transport(format!("failed to build HTTP client: {e}")))?;

    let initial_auth = resolve_bearer(&ctx.auth_env, &ctx.store, false).await?;
    let refreshable = matches!(
        initial_auth.source,
        AuthSource::StoredSession | AuthSource::ClientCredentialsEnv
    );
    let session_id: Arc<RwLock<Option<String>>> = Arc::new(RwLock::new(None));
    let stdout_lock = Arc::new(Mutex::new(()));
    let mut notif_task: Option<tokio::task::JoinHandle<()>> = None;

    let stdin = tokio::io::stdin();
    let mut reader = BufReader::new(stdin);

    loop {
        let line = match read_bounded_line(&mut reader, MAX_JSONRPC_LINE_BYTES)
            .await
            .map_err(|e| CliError::General(format!("failed to read stdin: {e}")))?
        {
            BoundedLine::Eof => break,
            BoundedLine::TooLong => {
                let err_obj = jsonrpc_error_with_id(
                    serde_json::Value::Null,
                    -32602,
                    "request exceeds 65536-byte limit",
                );
                write_stdout_line(&stdout_lock, &err_obj)?;
                continue;
            }
            BoundedLine::Line(line) => line,
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let mut token = resolve_bearer(&ctx.auth_env, &ctx.store, false)
            .await?
            .token;
        let current_sid = session_id.read().await.clone();

        let mut resp =
            send_mcp_post(&http, &endpoint, &token, current_sid.as_deref(), trimmed).await?;
        if resp.status().as_u16() == 401 && refreshable {
            token = resolve_bearer(&ctx.auth_env, &ctx.store, true).await?.token;
            resp = send_mcp_post(&http, &endpoint, &token, current_sid.as_deref(), trimmed).await?;
        }

        if let Some(new_sid) = resp
            .headers()
            .get(MCP_SESSION_HEADER)
            .and_then(|v| v.to_str().ok())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        {
            let mut guard = session_id.write().await;
            let changed = guard.as_deref() != Some(new_sid.as_str());
            if changed {
                *guard = Some(new_sid.clone());
                drop(guard);
                if let Some(prev) = notif_task.take() {
                    prev.abort();
                }
                notif_task = Some(spawn_notification_stream(
                    http.clone(),
                    endpoint.clone(),
                    token.clone(),
                    new_sid,
                    Arc::clone(&stdout_lock),
                ));
            }
        }

        let status = resp.status().as_u16();
        if status == 202 {
            continue;
        }
        if !resp.status().is_success() {
            let body = resp.text().await.unwrap_or_default();
            let msg = format!("MCP server returned HTTP {status}: {}", body.trim());
            let err_obj = jsonrpc_error(trimmed, -32000, &msg);
            write_stdout_line(&stdout_lock, &err_obj)?;
            continue;
        }

        let content_type = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();

        if content_type.starts_with("text/event-stream") {
            let mut parser = SseParser::default();
            let mut stream = resp.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk =
                    chunk.map_err(|e| CliError::Transport(format!("MCP SSE read error: {e}")))?;
                for ev in parser.push_bytes(&chunk) {
                    let payload = ev.data.trim();
                    if !payload.is_empty() {
                        write_stdout_line(&stdout_lock, payload)?;
                    }
                }
            }
            for ev in parser.finish() {
                let payload = ev.data.trim();
                if !payload.is_empty() {
                    write_stdout_line(&stdout_lock, payload)?;
                }
            }
        } else {
            let body = resp
                .text()
                .await
                .map_err(|e| CliError::Transport(format!("MCP response read error: {e}")))?;
            let payload = body.trim();
            if !payload.is_empty() {
                // Ensure a single newline-delimited JSON line.
                let compact = match serde_json::from_str::<serde_json::Value>(payload) {
                    Ok(v) => serde_json::to_string(&v).unwrap_or_else(|_| payload.to_string()),
                    Err(_) => payload.replace(['\r', '\n'], ""),
                };
                write_stdout_line(&stdout_lock, &compact)?;
            }
        }
    }

    if let Some(task) = notif_task {
        task.abort();
    }

    if let Some(sid) = session_id.read().await.clone()
        && let Ok(auth) = resolve_bearer(&ctx.auth_env, &ctx.store, false).await
    {
        let _ = http
            .delete(&endpoint)
            .bearer_auth(&auth.token)
            .header(MCP_SESSION_HEADER, sid)
            .timeout(Duration::from_secs(5))
            .send()
            .await;
    }

    Ok(exit_code::OK)
}

async fn send_mcp_post(
    http: &Client,
    endpoint: &str,
    token: &str,
    session_id: Option<&str>,
    body: &str,
) -> Result<reqwest::Response> {
    let mut req = http
        .post(endpoint)
        .bearer_auth(token)
        .header(CONTENT_TYPE, "application/json")
        .header(ACCEPT, "application/json, text/event-stream")
        .body(body.to_string());
    if let Some(sid) = session_id {
        req = req.header(MCP_SESSION_HEADER, sid);
    }
    req.send()
        .await
        .map_err(|e| CliError::Transport(format!("MCP POST failed: {e}")))
}

fn spawn_notification_stream(
    http: Client,
    endpoint: String,
    token: String,
    session_id: String,
    stdout_lock: Arc<Mutex<()>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let Ok(resp) = http
            .get(&endpoint)
            .bearer_auth(&token)
            .header(ACCEPT, "text/event-stream")
            .header(MCP_SESSION_HEADER, &session_id)
            .send()
            .await
        else {
            return;
        };
        if !resp.status().is_success() {
            return;
        }
        let mut parser = SseParser::default();
        let mut stream = resp.bytes_stream();
        while let Some(Ok(chunk)) = stream.next().await {
            for ev in parser.push_bytes(&chunk) {
                let payload = ev.data.trim();
                if !payload.is_empty() && write_stdout_line(&stdout_lock, payload).is_err() {
                    return;
                }
            }
        }
        for ev in parser.finish() {
            let payload = ev.data.trim();
            if !payload.is_empty() && write_stdout_line(&stdout_lock, payload).is_err() {
                return;
            }
        }
    })
}

fn write_stdout_line(lock: &Mutex<()>, line: &str) -> Result<()> {
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut out = io::stdout().lock();
    out.write_all(line.as_bytes())
        .and_then(|()| out.write_all(b"\n"))
        .and_then(|()| out.flush())
        .map_err(|e| CliError::General(format!("failed to write stdout: {e}")))
}

#[derive(Debug, PartialEq, Eq)]
enum BoundedLine {
    Eof,
    Line(String),
    TooLong,
}

/// Read one line capped at `max_bytes` (excluding the trailing `\r?\n`) without
/// buffering unbounded bytes in memory. When a line exceeds `max_bytes`, all
/// remaining bytes up to the next `\n` (or EOF) are drained and discarded.
async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> std::io::Result<BoundedLine> {
    let mut buf = Vec::new();
    let mut oversized = false;
    let limit = max_bytes.saturating_add(1);

    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if oversized || buf.len() > max_bytes {
                return Ok(BoundedLine::TooLong);
            }
            if buf.is_empty() {
                return Ok(BoundedLine::Eof);
            }
            break;
        }

        if let Some(nl_pos) = available.iter().position(|&b| b == b'\n') {
            let segment = &available[..nl_pos];
            if !oversized {
                let is_crlf_split = segment.is_empty() && buf.last() == Some(&b'\r');
                let content = if is_crlf_split {
                    buf.pop();
                    segment
                } else {
                    segment.strip_suffix(b"\r").unwrap_or(segment)
                };
                if buf.len().saturating_add(content.len()) > max_bytes {
                    oversized = true;
                } else {
                    buf.extend_from_slice(content);
                }
            }
            reader.consume(nl_pos + 1);
            return if oversized {
                Ok(BoundedLine::TooLong)
            } else {
                String::from_utf8(buf)
                    .map(BoundedLine::Line)
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
            };
        }

        let len = available.len();
        if !oversized {
            if buf.len() == limit {
                // Previous chunk ended with a lone '\r' right at max_bytes + 1,
                // and the next byte is not '\n', so this line exceeds the cap.
                oversized = true;
                buf = Vec::new();
            } else {
                let new_len = buf.len().saturating_add(len);
                if new_len <= max_bytes || (new_len == limit && available.last() == Some(&b'\r')) {
                    buf.extend_from_slice(available);
                } else {
                    oversized = true;
                    buf = Vec::new();
                }
            }
        }
        reader.consume(len);
    }

    String::from_utf8(buf)
        .map(BoundedLine::Line)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

fn jsonrpc_error(raw_req: &str, code: i64, message: &str) -> String {
    let id = serde_json::from_str::<serde_json::Value>(raw_req)
        .ok()
        .and_then(|v| v.get("id").cloned())
        .unwrap_or(serde_json::Value::Null);
    jsonrpc_error_with_id(id, code, message)
}

fn jsonrpc_error_with_id(id: serde_json::Value, code: i64, message: &str) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    })
    .to_string()
}

/// Build the `/mcp` endpoint URL with optional `env`, `mode`, and `surface` query params.
pub fn build_mcp_url(api_base: &str, args: &McpArgs) -> Result<String> {
    let mut url = Url::parse(&format!("{}/mcp", api_base.trim_end_matches('/')))
        .map_err(|e| CliError::InvalidArg(format!("invalid MCP endpoint URL: {e}")))?;
    if args.env.is_some() || args.mode.is_some() || args.surface.is_some() {
        let mut qp = url.query_pairs_mut();
        if let Some(env) = &args.env {
            qp.append_pair("env", env);
        }
        if let Some(mode) = &args.mode {
            qp.append_pair("mode", mode);
        }
        if let Some(surface) = &args.surface {
            qp.append_pair("surface", surface);
        }
    }
    Ok(url.to_string())
}

/// Render an MCP client configuration snippet for `claude`, `cursor`, or `codex`.
pub fn render_client_config(
    client: &str,
    org: Option<&str>,
    staging: bool,
    args: &McpArgs,
) -> Result<String> {
    let mut cli_args = vec!["mcp".to_string()];
    if let Some(o) = org {
        cli_args.push("--org".to_string());
        cli_args.push(o.to_string());
    }
    if staging {
        cli_args.push("--staging".to_string());
    }
    if let Some(env) = &args.env {
        cli_args.push("--env".to_string());
        cli_args.push(env.clone());
    }
    if let Some(mode) = &args.mode {
        cli_args.push("--mode".to_string());
        cli_args.push(mode.clone());
    }
    if let Some(surface) = &args.surface {
        cli_args.push("--surface".to_string());
        cli_args.push(surface.clone());
    }

    match client {
        "claude" | "cursor" => serde_json::to_string_pretty(&json!({
            "mcpServers": {
                "cua-cloud": {
                    "command": "cua",
                    "args": cli_args,
                }
            }
        }))
        .map_err(|e| CliError::General(format!("failed to render config: {e}"))),
        "codex" => {
            let quoted: Vec<String> = cli_args
                .iter()
                .map(|a| serde_json::to_string(a).unwrap_or_else(|_| format!("\"{a}\"")))
                .collect();
            Ok(format!(
                "[mcp_servers.cua_cloud]\ncommand = \"cua\"\nargs = [{}]",
                quoted.join(", ")
            ))
        }
        other => Err(CliError::InvalidArg(format!(
            "unsupported --print-config client '{other}': expected claude, codex, or cursor"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_args() -> McpArgs {
        McpArgs {
            env: None,
            mode: None,
            surface: None,
            print_config: None,
            permissions: None,
            sandbox: None,
            member: None,
        }
    }

    #[test]
    fn builds_mcp_url_with_optional_query_params() {
        assert_eq!(
            build_mcp_url("https://acme.mac.cua.sh", &empty_args()).unwrap(),
            "https://acme.mac.cua.sh/mcp"
        );
        let mut args = empty_args();
        args.env = Some("eval-1".into());
        args.mode = Some("driver".into());
        args.surface = Some("packed".into());
        assert_eq!(
            build_mcp_url("https://acme.mac.cua.sh/", &args).unwrap(),
            "https://acme.mac.cua.sh/mcp?env=eval-1&mode=driver&surface=packed"
        );
    }

    #[test]
    fn renders_client_configs() {
        let mut args = empty_args();
        args.env = Some("eval-1".into());
        let json_cfg = render_client_config("cursor", Some("acme"), false, &args).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json_cfg).unwrap();
        assert_eq!(parsed["mcpServers"]["cua-cloud"]["command"], "cua");
        assert_eq!(
            parsed["mcpServers"]["cua-cloud"]["args"],
            json!(["mcp", "--org", "acme", "--env", "eval-1"])
        );

        let toml_cfg = render_client_config("codex", Some("acme"), true, &args).unwrap();
        assert!(toml_cfg.contains("[mcp_servers.cua_cloud]"));
        assert!(toml_cfg.contains("command = \"cua\""));
        assert!(toml_cfg.contains("\"--staging\""));
    }

    #[tokio::test]
    async fn bounded_line_reader_enforces_cap_and_drains_oversized_lines() {
        let mut input = Vec::new();
        input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":42,\"pad\":\"");
        input.extend(std::iter::repeat_n(b'a', MAX_JSONRPC_LINE_BYTES * 3));
        input.extend_from_slice(b"\"}\n");
        input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"ping\"}\n");
        // Oversized line with invalid UTF-8 and no trailing newline.
        input.extend(std::iter::repeat_n(0xffu8, MAX_JSONRPC_LINE_BYTES + 128));

        let mut reader = BufReader::new(input.as_slice());
        assert_eq!(
            read_bounded_line(&mut reader, MAX_JSONRPC_LINE_BYTES)
                .await
                .unwrap(),
            BoundedLine::TooLong
        );
        assert_eq!(
            read_bounded_line(&mut reader, MAX_JSONRPC_LINE_BYTES)
                .await
                .unwrap(),
            BoundedLine::Line("{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"ping\"}".to_string())
        );
        assert_eq!(
            read_bounded_line(&mut reader, MAX_JSONRPC_LINE_BYTES)
                .await
                .unwrap(),
            BoundedLine::TooLong
        );
        assert_eq!(
            read_bounded_line(&mut reader, MAX_JSONRPC_LINE_BYTES)
                .await
                .unwrap(),
            BoundedLine::Eof
        );

        let err: serde_json::Value = serde_json::from_str(&jsonrpc_error_with_id(
            serde_json::Value::Null,
            -32602,
            "request exceeds 65536-byte limit",
        ))
        .unwrap();
        assert_eq!(err["jsonrpc"], "2.0");
        assert!(err["id"].is_null());
        assert_eq!(err["error"]["code"], -32602);
    }

    #[tokio::test]
    async fn bounded_line_reader_handles_exact_limit_and_split_crlf() {
        // Exact limit with LF, CRLF, and split CRLF across a 5-byte reader buffer.
        let mut reader = BufReader::with_capacity(5, &b"abcd\nabcd\r\nabcde\nabcd\r"[..]);
        assert_eq!(
            read_bounded_line(&mut reader, 4).await.unwrap(),
            BoundedLine::Line("abcd".to_string())
        );
        assert_eq!(
            read_bounded_line(&mut reader, 4).await.unwrap(),
            BoundedLine::Line("abcd".to_string())
        );
        assert_eq!(
            read_bounded_line(&mut reader, 4).await.unwrap(),
            BoundedLine::TooLong
        );
        // Bare CR at EOF without LF counts as a 5th byte and exceeds cap 4.
        assert_eq!(
            read_bounded_line(&mut reader, 4).await.unwrap(),
            BoundedLine::TooLong
        );
        assert_eq!(
            read_bounded_line(&mut reader, 4).await.unwrap(),
            BoundedLine::Eof
        );
    }
}
