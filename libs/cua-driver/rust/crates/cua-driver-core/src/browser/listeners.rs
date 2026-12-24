// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Endpoint discovery where a launcher, browser and listener can have
//! different PIDs. The adapter supplies lifetime-checked native snapshots.

use super::{
    profile::{self, Discovery},
    types::EndpointTransport,
    BrowserRefusal, BrowserRefusalCode, OwnedEndpoint,
};
use std::{future::Future, time::Duration};

#[derive(Clone, Copy)]
pub struct ListenerProbe {
    pub attempts: usize,
    pub delay: Duration,
}

impl ListenerProbe {
    async fn retry<T, F: Future<Output = Result<Option<T>, BrowserRefusal>>>(
        self,
        mut inspect: impl FnMut() -> F,
    ) -> Result<Option<T>, BrowserRefusal> {
        let mut remaining = self.attempts.saturating_sub(1);
        loop {
            let result = inspect().await?;
            if result.is_some() || remaining == 0 {
                return Ok(result);
            }
            remaining -= 1;
            tokio::time::sleep(self.delay).await;
        }
    }

    pub async fn owns<F: Future<Output = Result<Vec<u16>, BrowserRefusal>>>(
        self,
        port: u16,
        ports: impl Fn() -> F,
    ) -> Result<bool, BrowserRefusal> {
        Ok(self
            .retry(|| async { Ok(ports().await?.contains(&port).then_some(())) })
            .await?
            .is_some())
    }

    /// Re-read the socket owner after the HTTP probe. A changing owner
    /// never contributes evidence, even when the port number stays fixed.
    pub async fn discover<L, A>(
        self,
        pid: i64,
        context: &str,
        expected: Option<&str>,
        listeners: impl Fn() -> L,
        allowed: impl Fn(u32) -> A,
    ) -> Discovery
    where
        L: Future<Output = Result<Vec<(u16, u32)>, BrowserRefusal>>,
        A: Future<Output = Result<bool, BrowserRefusal>>,
    {
        let expected_port = expected
            .map(|url| {
                profile::literal_loopback_websocket_port(url).ok_or_else(|| {
                    BrowserRefusal::new(
                        BrowserRefusalCode::BrowserEndpointOwnerMismatch,
                        "the driver-spawned browser endpoint is not loopback-only",
                    )
                })
            })
            .transpose()?;
        self.retry(|| async {
            let mut found = Vec::new();
            for (port, owner) in listeners().await? {
                if expected_port.is_some_and(|p| p != port) || !allowed(owner).await? {
                    continue;
                }
                let Some(url) = profile::browser_websocket_url(port, true).await else {
                    continue;
                };
                if expected.is_some_and(|approved| approved != url) {
                    continue;
                }
                if listeners().await?.contains(&(port, owner)) {
                    found.push((port, url, owner));
                }
            }
            let transport = if expected.is_some() {
                EndpointTransport::SpawnedExact
            } else {
                EndpointTransport::LegacyJsonVersion
            };
            select_unique_owned_endpoint(pid, found, context, transport)
        })
        .await
    }
}

fn owned_endpoint_from_listener(
    root_pid: i64,
    port: u16,
    ws_url: String,
    listener_pid: u32,
    context: &str,
    transport: EndpointTransport,
) -> OwnedEndpoint {
    let detail = format!("{context}; exact loopback listener pid {listener_pid}");
    let mut endpoint = OwnedEndpoint::listener(root_pid, port, ws_url, detail);
    endpoint.transport = transport;
    endpoint.ownership.listener_pid = Some(listener_pid.into());
    endpoint
}

fn select_unique_owned_endpoint(
    pid: i64,
    mut found: Vec<(u16, String, u32)>,
    context: &str,
    transport: EndpointTransport,
) -> Discovery {
    if found.len() > 1 {
        let candidates:Vec<_> = found
            .iter()
            .map(|(port, _, listener_pid)| {
                serde_json::json!({"port": port, "listener_pid": listener_pid})
            })
            .collect();
        return Err(BrowserRefusal::new(
            BrowserRefusalCode::BrowserBindingAmbiguous,
            "multiple browser-level DevTools endpoints satisfy the approved ownership scope",
        )
        .with_detail(serde_json::json!({"candidates":candidates})));
    }
    Ok(found.pop().map(|(port, url, owner)| {
        owned_endpoint_from_listener(pid, port, url, owner, context, transport)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn endpoint_discovery_retries_only_empty_socket_snapshots() {
        let probe = ListenerProbe {
            attempts: 4,
            delay: Duration::ZERO,
        };
        let mut calls = 0;
        let port = probe
            .retry(|| {
                calls += 1;
                std::future::ready(Ok((calls >= 3).then_some(9222)))
            })
            .await
            .unwrap();
        assert_eq!((port, calls), (Some(9222), 3));
    }

    #[tokio::test]
    async fn endpoint_ownership_retries_only_transient_absence() {
        let probe = ListenerProbe {
            attempts: 3,
            delay: Duration::ZERO,
        };
        for (ready, expected) in [(1, true), (3, true), (4, false)] {
            let calls = AtomicUsize::new(0);
            let owned = probe
                .owns(9222, || {
                    let attempt = calls.fetch_add(1, Ordering::Relaxed) + 1;
                    std::future::ready(Ok(if attempt >= ready {
                        vec![9222]
                    } else {
                        vec![9333]
                    }))
                })
                .await
                .unwrap();
            assert_eq!(owned, expected);
            assert_eq!(calls.into_inner(), ready.min(3));
        }
        let calls = AtomicUsize::new(0);
        let result = probe
            .owns(9222, || {
                calls.fetch_add(1, Ordering::Relaxed);
                std::future::ready(Err(BrowserRefusal::new(
                    BrowserRefusalCode::BrowserRouteUnavailable,
                    "no socket table",
                )))
            })
            .await;
        assert_eq!(
            result.unwrap_err().code,
            BrowserRefusalCode::BrowserRouteUnavailable
        );
        assert_eq!(calls.into_inner(), 1);
    }
    #[test]
    fn process_tree_endpoint_uses_the_authorized_root_and_retains_listener_evidence() {
        let endpoint = owned_endpoint_from_listener(
            42,
            9222,
            "ws://127.0.0.1:9222/devtools/browser/id".to_owned(),
            43,
            "verified process tree",
            EndpointTransport::EmbeddedDescendant,
        );

        assert_eq!(endpoint.ownership.owner_pid, 42);
        assert_eq!(endpoint.ownership.listener_pid, Some(43));
        assert_eq!(endpoint.http_port, Some(9222));
        assert!(endpoint
            .ownership
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("exact loopback listener pid 43")));
    }
    #[test]
    fn owned_endpoint_selection_requires_exactly_one_lifetime_matched_listener() {
        assert!(select_unique_owned_endpoint(
            42,
            Vec::new(),
            "verified process tree",
            EndpointTransport::LegacyJsonVersion,
        )
        .expect("empty discovery is not an error")
        .is_none());

        let selected = select_unique_owned_endpoint(
            42,
            vec![(
                9222,
                "ws://127.0.0.1:9222/devtools/browser/edge".to_owned(),
                43,
            )],
            "verified process tree",
            EndpointTransport::LegacyJsonVersion,
        )
        .expect("one lifetime-matched listener")
        .expect("selected endpoint");
        assert_eq!(selected.http_port, Some(9222));
        assert_eq!(selected.ownership.listener_pid, Some(43));

        let ambiguous = select_unique_owned_endpoint(
            42,
            vec![
                (
                    9222,
                    "ws://127.0.0.1:9222/devtools/browser/a".to_owned(),
                    43,
                ),
                (
                    9333,
                    "ws://127.0.0.1:9333/devtools/browser/b".to_owned(),
                    44,
                ),
            ],
            "verified process tree",
            EndpointTransport::LegacyJsonVersion,
        )
        .expect_err("multiple lifetime-matched listeners must be refused");
        assert_eq!(ambiguous.code, BrowserRefusalCode::BrowserBindingAmbiguous);
        let candidates = ambiguous
            .detail
            .as_ref()
            .and_then(|detail| detail.get("candidates"))
            .and_then(serde_json::Value::as_array)
            .expect("candidate detail");
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0]["port"], 9222);
        assert_eq!(candidates[0]["listener_pid"], 43);
        assert_eq!(candidates[1]["port"], 9333);
        assert_eq!(candidates[1]["listener_pid"], 44);
    }

    #[tokio::test]
    async fn a_port_reassigned_during_the_http_probe_is_not_evidence() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for stable in [false, true] {
            let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = socket.local_addr().unwrap().port();
            let route = format!("ws://127.0.0.1:{port}/devtools/browser/id");
            let reply=format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{{\"webSocketDebuggerUrl\":\"{route}\"}}");
            let server = tokio::spawn(async move {
                let (mut client, _) = socket.accept().await.unwrap();
                let mut buf = [0; 1024];
                let n = client.read(&mut buf).await.unwrap();
                assert!(buf[..n].starts_with(b"GET /json/version "));
                client.write_all(reply.as_bytes()).await.unwrap();
            });
            let calls = AtomicUsize::new(0);
            let result = ListenerProbe {
                attempts: 1,
                delay: Duration::ZERO,
            }
            .discover(
                10,
                "fixture",
                Some(&route),
                || {
                    let first = calls.fetch_add(1, Ordering::Relaxed) == 0;
                    std::future::ready(Ok(vec![(port, if first || stable { 11 } else { 12 })]))
                },
                |_| std::future::ready(Ok(true)),
            )
            .await
            .unwrap();
            server.await.unwrap();
            assert_eq!(calls.into_inner(), 2);
            assert_eq!(result.is_some(), stable);
            if let Some(endpoint) = result {
                assert_eq!(endpoint.ownership.owner_pid, 10);
                assert_eq!(endpoint.ownership.listener_pid, Some(11));
                assert_eq!(endpoint.transport, EndpointTransport::SpawnedExact);
            }
        }
    }
}
