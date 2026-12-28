//! With `HTTP_PROXY` set, requests to this computer's `lume serve` (they carry
//! its API token) go to it and not to the proxy. A test binary of its own:
//! the environment is read when the first client is made.
#![cfg(feature = "lume")]

use cua_vmm::lume::LumeClient;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test]
async fn the_api_token_never_reaches_the_proxy() {
    let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let serve = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    // SAFETY: the only test here, before anything reads the environment.
    unsafe {
        let url = format!("http://{}", proxy.local_addr().unwrap());
        for k in ["HTTP_PROXY", "http_proxy", "ALL_PROXY"] {
            std::env::set_var(k, &url);
        }
        for k in ["NO_PROXY", "no_proxy"] {
            std::env::remove_var(k);
        }
        std::env::set_var("LUME_API_TOKEN", "the-token");
    }
    let client = LumeClient::new(format!("http://{}", serve.local_addr().unwrap()));
    let answer = |l: tokio::net::TcpListener| async move {
        let (mut s, _) = l.accept().await.unwrap();
        let mut buf = vec![0u8; 8192];
        let n = s.read(&mut buf).await.unwrap();
        s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\n[]")
            .await
            .unwrap();
        String::from_utf8_lossy(&buf[..n]).into_owned()
    };
    let listed = tokio::spawn(async move { client.list().await });
    tokio::select! {
        seen = answer(proxy) => panic!("sent to the proxy: {seen}"),
        seen = answer(serve) => assert!(seen.contains("Bearer the-token"), "{seen}"),
    }
    assert!(listed.await.unwrap().unwrap().is_empty());
}
