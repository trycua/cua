// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua ssh` (WebSocket PTY attach) and `cua exec` (JSON, SSE `--stream`, or piped WS `-i`).

use std::collections::BTreeMap;
use std::io::{self, Write};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio_tungstenite::tungstenite::Message;

use crate::cli::{ExecArgs, SshArgs};
use crate::client::{
    ExecRequest, SseEvent, WS_MAX_FRAME_BYTES, WS_SUBPROTOCOL_ATTACH, encode_path_segment,
};
use crate::commands::{
    RuntimeContext, is_stdin_tty, is_stdout_tty, parse_env_vars, print_json, print_ndjson,
};
use crate::error::{CliError, Result, exit_code};

const TAG_STDIN: u8 = 0x00;
const TAG_STDOUT: u8 = 0x01;
const TAG_STDERR: u8 = 0x02;
const STDIN_CHUNK_BYTES: usize = 32 * 1024;

#[derive(Debug, Serialize)]
struct AttachStart {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    argv: Vec<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    env_vars: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cwd: Option<String>,
    tty: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    cols: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rows: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    context: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AttachControl {
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(default)]
    exit_code: Option<i32>,
    #[serde(default)]
    code: Option<i32>,
    #[serde(default)]
    message: Option<String>,
}

pub async fn run_ssh(ctx: &RuntimeContext, args: &SshArgs) -> Result<i32> {
    let env_vars = parse_env_vars(&args.env_vars)?;
    let tty = !args.no_tty && is_stdin_tty() && is_stdout_tty();
    if tty && args.context.as_deref() == Some("desktop") {
        return Err(CliError::InvalidArg(
            "--context desktop does not support TTY allocation; pass -T".to_string(),
        ));
    }
    let spec = AttachSpec {
        env_ref: args.env.clone(),
        argv: args.cmd.clone(),
        env_vars,
        cwd: args.cwd.clone(),
        tty,
        context: args.context.clone(),
    };
    run_attach(ctx, spec).await
}

pub async fn run_exec(ctx: &RuntimeContext, args: &ExecArgs) -> Result<i32> {
    let env_vars = parse_env_vars(&args.env_vars)?;
    if args.interactive {
        let spec = AttachSpec {
            env_ref: args.env.clone(),
            argv: args.cmd.clone(),
            env_vars,
            cwd: args.cwd.clone(),
            tty: false,
            context: args.context.clone(),
        };
        return run_attach(ctx, spec).await;
    }

    let req = ExecRequest {
        argv: args.cmd.clone(),
        env_vars,
        cwd: args.cwd.clone(),
        timeout_seconds: args.timeout,
        context: args.context.clone(),
        encoding: Some("utf-8".to_string()),
    };
    let client = ctx.client().await?;

    if args.stream {
        let mut remote_exit: Option<i32> = None;
        let json_mode = ctx.global.json;
        client
            .exec_stream(&args.env, &req, |ev| {
                if let Some(code) = handle_exec_sse_event(&ev, json_mode)? {
                    remote_exit = Some(code);
                }
                Ok(())
            })
            .await?;
        let _ = io::stdout().flush();
        let _ = io::stderr().flush();
        return Ok(remote_exit.unwrap_or(exit_code::OK));
    }

    let resp = client.exec(&args.env, &req).await?;
    if ctx.global.json {
        print_json(&resp)?;
    } else {
        write_decoded(&resp.stdout, &resp.encoding, false)?;
        write_decoded(&resp.stderr, &resp.encoding, true)?;
    }
    Ok(resp.exit_code)
}

fn write_decoded(payload: &str, encoding: &str, is_stderr: bool) -> Result<()> {
    if payload.is_empty() {
        return Ok(());
    }
    let bytes = if encoding.eq_ignore_ascii_case("base64") {
        BASE64
            .decode(payload)
            .map_err(|e| CliError::Transport(format!("invalid base64 command output: {e}")))?
    } else {
        payload.as_bytes().to_vec()
    };
    if is_stderr {
        let mut err = io::stderr().lock();
        err.write_all(&bytes)
            .and_then(|()| err.flush())
            .map_err(|e| CliError::General(format!("failed to write stderr: {e}")))?;
    } else {
        let mut out = io::stdout().lock();
        out.write_all(&bytes)
            .and_then(|()| out.flush())
            .map_err(|e| CliError::General(format!("failed to write stdout: {e}")))?;
    }
    Ok(())
}

fn handle_exec_sse_event(ev: &SseEvent, json_mode: bool) -> Result<Option<i32>> {
    let kind = ev.event.as_deref().unwrap_or("message");
    if json_mode {
        let parsed: Value =
            serde_json::from_str(&ev.data).unwrap_or(Value::String(ev.data.clone()));
        print_ndjson(&json!({ "event": kind, "data": parsed }))?;
        if kind == "exit" {
            return Ok(extract_exit_code(&ev.data));
        }
        return Ok(None);
    }
    match kind {
        "stdout" => {
            let (text, enc) = extract_stream_chunk(&ev.data);
            write_decoded(&text, &enc, false)?;
            Ok(None)
        }
        "stderr" => {
            let (text, enc) = extract_stream_chunk(&ev.data);
            write_decoded(&text, &enc, true)?;
            Ok(None)
        }
        "exit" => Ok(extract_exit_code(&ev.data)),
        "error" => {
            eprintln!("error: {}", ev.data);
            Ok(Some(exit_code::FAILURE))
        }
        _ => Ok(None),
    }
}

fn extract_stream_chunk(raw: &str) -> (String, String) {
    if let Ok(val) = serde_json::from_str::<Value>(raw) {
        if let Some(s) = val.as_str() {
            return (s.to_string(), "utf-8".to_string());
        }
        let enc = val
            .get("encoding")
            .and_then(Value::as_str)
            .unwrap_or("utf-8")
            .to_string();
        for key in ["data", "chunk", "text"] {
            if let Some(s) = val.get(key).and_then(Value::as_str) {
                return (s.to_string(), enc);
            }
        }
    }
    (raw.to_string(), "utf-8".to_string())
}

fn extract_exit_code(raw: &str) -> Option<i32> {
    let trimmed = raw.trim();
    if let Ok(n) = trimmed.parse::<i32>() {
        return Some(n);
    }
    let val = serde_json::from_str::<Value>(trimmed).ok()?;
    val.get("exit_code")
        .or_else(|| val.get("code"))
        .and_then(Value::as_i64)
        .map(|n| n as i32)
}

struct AttachSpec {
    env_ref: String,
    argv: Vec<String>,
    env_vars: BTreeMap<String, String>,
    cwd: Option<String>,
    tty: bool,
    context: Option<String>,
}

async fn run_attach(ctx: &RuntimeContext, spec: AttachSpec) -> Result<i32> {
    let client = ctx.client().await?;
    let path = format!("/v1/envs/{}/attach", encode_path_segment(&spec.env_ref));
    let ws = client.connect_ws(&path, WS_SUBPROTOCOL_ATTACH).await?;
    let (mut ws_tx, mut ws_rx) = ws.split();

    let (cols, rows) = if spec.tty {
        terminal_size()
            .map(|(c, r)| (Some(c), Some(r)))
            .unwrap_or((Some(80), Some(24)))
    } else {
        (None, None)
    };

    let start = AttachStart {
        kind: "start",
        argv: spec.argv,
        env_vars: spec.env_vars,
        cwd: spec.cwd,
        tty: spec.tty,
        cols,
        rows,
        context: spec.context,
    };
    let start_json = serde_json::to_string(&start)
        .map_err(|e| CliError::General(format!("failed to encode attach start frame: {e}")))?;
    ws_tx
        .send(Message::text(start_json))
        .await
        .map_err(|e| CliError::Transport(format!("failed to send attach start frame: {e}")))?;

    let _raw_guard = if spec.tty {
        RawModeGuard::enter().ok()
    } else {
        None
    };

    let (stdin_tx, mut stdin_rx) = tokio::sync::mpsc::channel::<Option<Vec<u8>>>(16);
    let stdin_task = tokio::spawn(async move {
        let mut stdin = tokio::io::stdin();
        let mut buf = vec![0u8; STDIN_CHUNK_BYTES.min(WS_MAX_FRAME_BYTES - 1)];
        loop {
            match stdin.read(&mut buf).await {
                Ok(0) => {
                    let _ = stdin_tx.send(None).await;
                    break;
                }
                Ok(n) => {
                    let mut frame = Vec::with_capacity(1 + n);
                    frame.push(TAG_STDIN);
                    frame.extend_from_slice(&buf[..n]);
                    if stdin_tx.send(Some(frame)).await.is_err() {
                        break;
                    }
                }
                Err(_) => {
                    let _ = stdin_tx.send(None).await;
                    break;
                }
            }
        }
    });

    #[cfg(unix)]
    let mut sigwinch = if spec.tty {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change()).ok()
    } else {
        None
    };

    let mut stdin_closed = false;
    let mut remote_exit: Option<i32> = None;

    loop {
        #[cfg(unix)]
        let winch_fut = async {
            match sigwinch.as_mut() {
                Some(sig) => {
                    sig.recv().await;
                }
                None => std::future::pending::<()>().await,
            }
        };
        #[cfg(not(unix))]
        let winch_fut = std::future::pending::<()>();

        tokio::select! {
            msg = ws_rx.next() => {
                match msg {
                    Some(Ok(Message::Binary(data))) => {
                        let slice: &[u8] = data.as_ref();
                        if let Some((&tag, payload)) = slice.split_first() {
                            match tag {
                                TAG_STDOUT => {
                                    let mut out = io::stdout().lock();
                                    let _ = out.write_all(payload);
                                    let _ = out.flush();
                                }
                                TAG_STDERR => {
                                    let mut err = io::stderr().lock();
                                    let _ = err.write_all(payload);
                                    let _ = err.flush();
                                }
                                _ => {}
                            }
                        }
                    }
                    Some(Ok(Message::Text(text))) => {
                        if let Ok(ctrl) = serde_json::from_str::<AttachControl>(text.as_str()) {
                            match ctrl.kind.as_str() {
                                "exit" => {
                                    remote_exit = ctrl.exit_code.or(ctrl.code);
                                    break;
                                }
                                "error" => {
                                    if let Some(m) = ctrl.message {
                                        eprintln!("error: {m}");
                                    }
                                    remote_exit = Some(exit_code::FAILURE);
                                    break;
                                }
                                _ => {}
                            }
                        }
                    }
                    Some(Ok(Message::Ping(p))) => {
                        let _ = ws_tx.send(Message::Pong(p)).await;
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(_)) => {}
                    Some(Err(e)) => {
                        stdin_task.abort();
                        return Err(CliError::Transport(format!("attach stream error: {e}")));
                    }
                }
            }
            chunk = stdin_rx.recv(), if !stdin_closed => {
                match chunk {
                    Some(Some(frame)) => {
                        if ws_tx.send(Message::binary(frame)).await.is_err() {
                            break;
                        }
                    }
                    Some(None) | None => {
                        stdin_closed = true;
                        let eof = json!({ "type": "eof" }).to_string();
                        let _ = ws_tx.send(Message::text(eof)).await;
                    }
                }
            }
            () = winch_fut => {
                if let Some((c, r)) = terminal_size() {
                    let resize = json!({ "type": "resize", "cols": c, "rows": r }).to_string();
                    let _ = ws_tx.send(Message::text(resize)).await;
                }
            }
            ctrl_c = tokio::signal::ctrl_c(), if !spec.tty => {
                if ctrl_c.is_ok() {
                    stdin_task.abort();
                    return Err(CliError::Interrupted);
                }
            }
        }
    }

    stdin_task.abort();
    let _ = ws_tx.close().await;
    Ok(remote_exit.unwrap_or(exit_code::OK))
}

#[cfg(unix)]
fn terminal_size() -> Option<(u16, u16)> {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    // SAFETY: TIOCGWINSZ writes into a valid `winsize` struct for STDOUT_FILENO.
    let rc = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) };
    if rc == 0 && ws.ws_col > 0 && ws.ws_row > 0 {
        Some((ws.ws_col, ws.ws_row))
    } else {
        None
    }
}

#[cfg(not(unix))]
fn terminal_size() -> Option<(u16, u16)> {
    None
}

#[cfg(unix)]
struct RawModeGuard {
    original: libc::termios,
}

#[cfg(unix)]
impl RawModeGuard {
    fn enter() -> io::Result<Self> {
        let mut original: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: `original` is valid writable memory; tcgetattr inspects STDIN_FILENO.
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut original) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut raw = original;
        // SAFETY: `cfmakeraw` configures a local `termios` struct.
        unsafe { libc::cfmakeraw(&mut raw) };
        // SAFETY: applies raw terminal settings to STDIN_FILENO.
        if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { original })
    }
}

#[cfg(unix)]
impl Drop for RawModeGuard {
    fn drop(&mut self) {
        // SAFETY: restores the saved terminal attributes captured in `enter`.
        unsafe {
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.original);
        }
    }
}

#[cfg(not(unix))]
struct RawModeGuard;

#[cfg(not(unix))]
impl RawModeGuard {
    fn enter() -> io::Result<Self> {
        Ok(Self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_stream_chunks_and_exit_codes() {
        assert_eq!(
            extract_stream_chunk(r#"{"data":"hello\n"}"#),
            ("hello\n".into(), "utf-8".into())
        );
        assert_eq!(
            extract_stream_chunk(r#"{"chunk":"aGk=","encoding":"base64"}"#),
            ("aGk=".into(), "base64".into())
        );
        assert_eq!(
            extract_stream_chunk("plain"),
            ("plain".into(), "utf-8".into())
        );

        assert_eq!(extract_exit_code("0"), Some(0));
        assert_eq!(extract_exit_code(r#"{"exit_code":42}"#), Some(42));
        assert_eq!(extract_exit_code(r#"{"code":7}"#), Some(7));
        assert_eq!(extract_exit_code("not-a-code"), None);
    }
}
