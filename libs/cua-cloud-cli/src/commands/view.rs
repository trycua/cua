// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua view` / `cua vnc` loopback TCP proxy over `WS /v1/envs/{ref}/ports/{port}`.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;

use crate::auth::open_url_in_browser;
use crate::cli::ViewArgs;
use crate::client::{
    CloudClient, WS_MAX_FRAME_BYTES, WS_SUBPROTOCOL_PORTFORWARD, encode_path_segment,
};
use crate::commands::{RuntimeContext, print_json};
use crate::error::{CliError, Result, exit_code};

const DEFAULT_VIEWER_PORT: u16 = 8006;
const PROXY_BUF_BYTES: usize = 64 * 1024;

/// Parse and validate `--listen`, rejecting non-loopback addresses unless `allow_remote` is true.
pub fn parse_listen_addr(listen: &str, allow_remote: bool) -> Result<SocketAddr> {
    let trimmed = listen.trim();
    if let Ok(addr) = trimmed.parse::<SocketAddr>() {
        if !allow_remote && !addr.ip().is_loopback() {
            return Err(CliError::InvalidArg(format!(
                "refusing to bind --listen '{trimmed}' to a non-loopback address without --allow-remote"
            )));
        }
        return Ok(addr);
    }
    if let Some(port_str) = trimmed.strip_prefix("localhost:") {
        let port: u16 = port_str
            .parse()
            .map_err(|_| CliError::InvalidArg(format!("invalid --listen port in '{trimmed}'")))?;
        return Ok(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
    }
    Err(CliError::InvalidArg(format!(
        "invalid --listen address '{trimmed}': expected IP:PORT (e.g. 127.0.0.1:0 or [::1]:0)"
    )))
}

pub async fn run(ctx: &RuntimeContext, args: &ViewArgs) -> Result<i32> {
    if args.port == 0 {
        return Err(CliError::InvalidArg("--port must be 1..=65535".to_string()));
    }
    let bind_addr = parse_listen_addr(&args.listen, args.allow_remote)?;
    let client = Arc::new(ctx.client().await?);
    let ws_path = format!(
        "/v1/envs/{}/ports/{}",
        encode_path_segment(&args.env),
        args.port
    );

    let listener = TcpListener::bind(bind_addr)
        .await
        .map_err(|e| CliError::General(format!("failed to listen on {bind_addr}: {e}")))?;
    let local_addr = listener
        .local_addr()
        .map_err(|e| CliError::General(format!("failed to read local listener address: {e}")))?;
    let url = format!("http://{local_addr}/");

    if ctx.global.json {
        print_json(&json!({
            "env": args.env,
            "port": args.port,
            "listen": local_addr.to_string(),
            "url": if args.port == DEFAULT_VIEWER_PORT { Some(&url) } else { None },
        }))?;
    } else if ctx.global.quiet {
        if args.port == DEFAULT_VIEWER_PORT {
            println!("{url}");
        } else {
            println!("{local_addr}");
        }
    } else if args.port == DEFAULT_VIEWER_PORT {
        println!(
            "Forwarding desktop viewer for {} -> {url} (Ctrl+C to stop)",
            args.env
        );
    } else {
        println!(
            "Forwarding port {} of {} -> {local_addr} (Ctrl+C to stop)",
            args.port, args.env
        );
    }

    if !args.no_open && args.port == DEFAULT_VIEWER_PORT {
        if local_addr.ip().is_loopback() {
            let _ = open_url_in_browser(&url);
        } else {
            eprintln!("Skipping automatic browser open for non-loopback listener {local_addr}.");
        }
    }

    loop {
        tokio::select! {
            accepted = listener.accept() => {
                match accepted {
                    Ok((tcp, _peer)) => {
                        let client = Arc::clone(&client);
                        let path = ws_path.clone();
                        tokio::spawn(async move {
                            if let Err(err) = proxy_connection(client, &path, tcp).await {
                                eprintln!("tunnel error: {err}");
                            }
                        });
                    }
                    Err(err) => {
                        eprintln!("accept error: {err}");
                    }
                }
            }
            sig = tokio::signal::ctrl_c() => {
                if sig.is_ok() {
                    return Ok(exit_code::SIGINT);
                }
                break;
            }
        }
    }

    Ok(exit_code::OK)
}

async fn proxy_connection(client: Arc<CloudClient>, ws_path: &str, tcp: TcpStream) -> Result<()> {
    let ws = client
        .connect_ws(ws_path, WS_SUBPROTOCOL_PORTFORWARD)
        .await?;
    let (mut ws_tx, mut ws_rx) = ws.split();
    let (mut tcp_rx, mut tcp_tx) = tcp.into_split();

    let to_ws = tokio::spawn(async move {
        let mut buf = vec![0u8; PROXY_BUF_BYTES.min(WS_MAX_FRAME_BYTES)];
        loop {
            match tcp_rx.read(&mut buf).await {
                Ok(0) => {
                    let _ = ws_tx.close().await;
                    break;
                }
                Ok(n) => {
                    if ws_tx
                        .send(Message::binary(buf[..n].to_vec()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Err(_) => {
                    let _ = ws_tx.close().await;
                    break;
                }
            }
        }
    });

    while let Some(msg) = ws_rx.next().await {
        match msg {
            Ok(Message::Binary(data)) => {
                if tcp_tx.write_all(data.as_ref()).await.is_err() {
                    break;
                }
            }
            Ok(Message::Close(_)) => break,
            Ok(_) => {}
            Err(e) => {
                to_ws.abort();
                return Err(CliError::Transport(format!("WebSocket read error: {e}")));
            }
        }
    }
    let _ = tcp_tx.shutdown().await;
    to_ws.abort();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_guard_accepts_loopback_and_rejects_remote_by_default() {
        assert!(parse_listen_addr("127.0.0.1:0", false).is_ok());
        assert!(parse_listen_addr("127.0.0.1:8006", false).is_ok());
        assert!(parse_listen_addr("127.1.2.3:8006", false).is_ok());
        assert!(parse_listen_addr("[::1]:8006", false).is_ok());
        assert_eq!(
            parse_listen_addr("localhost:8006", false).unwrap(),
            "127.0.0.1:8006".parse::<SocketAddr>().unwrap()
        );

        assert!(parse_listen_addr("0.0.0.0:8006", false).is_err());
        assert!(parse_listen_addr("[::]:8006", false).is_err());
        assert!(parse_listen_addr("192.168.1.10:8006", false).is_err());
        assert!(parse_listen_addr("10.0.0.5:8006", false).is_err());
        assert!(parse_listen_addr("example.com:8006", false).is_err());

        assert!(parse_listen_addr("0.0.0.0:8006", true).is_ok());
        assert!(parse_listen_addr("[::]:8006", true).is_ok());
        assert!(parse_listen_addr("192.168.1.10:8006", true).is_ok());
    }
}
