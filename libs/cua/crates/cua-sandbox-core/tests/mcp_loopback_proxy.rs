//! With `HTTP_PROXY` set, requests to an MCP server on this computer (they
//! carry its token) go to it and not to the proxy. A test binary of its own:
//! the environment is read when a client is made.

use cua_sandbox_core::McpConfig;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test]
async fn the_token_never_reaches_the_proxy() {
    let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    // SAFETY: the only test here, before anything reads the environment.
    unsafe {
        let url = format!("http://{}", proxy.local_addr().unwrap());
        for k in ["HTTP_PROXY", "http_proxy", "ALL_PROXY"] {
            std::env::set_var(k, &url);
        }
        for k in ["NO_PROXY", "no_proxy"] {
            std::env::remove_var(k);
        }
    }
    let config = McpConfig {
        url: format!("http://{}/mcp", server.local_addr().unwrap()),
        headers: vec![("authorization".into(), "Bearer the-token".into())],
    };
    let first = |l: tokio::net::TcpListener| async move {
        let (mut s, _) = l.accept().await.unwrap();
        let mut buf = vec![0u8; 8192];
        let n = s.read(&mut buf).await.unwrap();
        let _ = s
            .write_all(b"HTTP/1.1 500 No\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
            .await;
        String::from_utf8_lossy(&buf[..n]).into_owned()
    };
    let connecting = tokio::spawn(async move { config.connect().await.map(drop) });
    tokio::select! {
        seen = first(proxy) => panic!("sent to the proxy: {seen}"),
        seen = first(server) => assert!(seen.contains("Bearer the-token"), "{seen}"),
    }
    connecting.abort();
}
