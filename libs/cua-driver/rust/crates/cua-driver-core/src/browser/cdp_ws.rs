// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One DevTools WebSocket. A reader task routes replies to callers by id and
//! projects page events into [`Pages`]. Only literal loopback endpoints are
//! accepted.

use super::state::{Dialog, Pages};
use futures_util::{
    stream::{SplitSink, SplitStream},
    SinkExt, StreamExt,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::{broadcast, oneshot, Mutex};
use tokio_tungstenite::tungstenite::{self, protocol::WebSocketConfig, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

const CALL_TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// A renderer stopped by a dialog nobody has seen cannot answer Page.enable.
const SUBSCRIBE_TIMEOUT: Duration = Duration::from_millis(750);
// Chromium sends each reply as one frame.
const MAX_MESSAGE_BYTES: usize = 64 * 1024 * 1024;
// A full DOM reply nests two levels per element and Chromium stops at 300.
const MAX_NESTING: usize = 512;

/// The commands a caller may send to a tab: no target management, network
/// interception, storage, debugger, file input or downloads.
pub struct CdpMethodPolicy;

const TAB_METHODS: &[&str] = &[
    "Accessibility.getAXNodeAndAncestors",
    "Accessibility.getChildAXNodes",
    "Accessibility.getFullAXTree",
    "Accessibility.getPartialAXTree",
    "Accessibility.getRootAXNode",
    "Accessibility.queryAXTree",
    "DOM.describeNode",
    "DOM.disable",
    "DOM.discardSearchResults",
    "DOM.enable",
    "DOM.focus",
    "DOM.getAttributes",
    "DOM.getBoxModel",
    "DOM.getContentQuads",
    "DOM.getDocument",
    "DOM.getFrameOwner",
    "DOM.getNodeForLocation",
    "DOM.getOuterHTML",
    "DOM.getSearchResults",
    "DOM.performSearch",
    "DOM.pushNodesByBackendIdsToFrontend",
    "DOM.querySelector",
    "DOM.querySelectorAll",
    "DOM.requestChildNodes",
    "DOM.requestNode",
    "DOM.resolveNode",
    "DOM.scrollIntoViewIfNeeded",
    "Emulation.resetPageScaleFactor",
    "Emulation.setEmulatedMedia",
    "Emulation.setPageScaleFactor",
    "Input.dispatchKeyEvent",
    "Input.dispatchMouseEvent",
    "Input.dispatchTouchEvent",
    "Input.imeSetComposition",
    "Input.insertText",
    "Page.bringToFront",
    "Page.captureScreenshot",
    "Page.getFrameTree",
    "Page.getLayoutMetrics",
    "Page.getNavigationHistory",
    "Page.handleJavaScriptDialog",
    "Page.navigate",
    "Page.navigateToHistoryEntry",
    "Page.reload",
    "Runtime.callFunctionOn",
    "Runtime.evaluate",
    "Runtime.getProperties",
    "Runtime.releaseObject",
    "Runtime.releaseObjectGroup",
];

impl CdpMethodPolicy {
    pub fn allows(method: &str) -> bool {
        TAB_METHODS.binary_search(&method).is_ok()
    }
}

/// Accept only `ws://` to a literal loopback host, never `wss`, a remote
/// host or credentials that could hide one.
pub fn validate_loopback_ws_url(raw: &str) -> Result<(), String> {
    use url::Host;
    let url = url::Url::parse(raw).map_err(|e| format!("invalid endpoint URL {raw}: {e}"))?;
    let loopback = match url.host() {
        Some(Host::Ipv4(ip)) => ip == std::net::Ipv4Addr::LOCALHOST,
        Some(Host::Ipv6(ip)) => ip == std::net::Ipv6Addr::LOCALHOST,
        Some(Host::Domain(name)) => name == "localhost",
        None => false,
    };
    if url.scheme() == "ws" && loopback && url.username().is_empty() && url.password().is_none() {
        Ok(())
    } else {
        Err(format!("endpoint {raw} is not a loopback ws:// address"))
    }
}

#[derive(Debug, Clone)]
pub struct CdpEvent {
    pub method: String,
    pub session_id: Option<String>,
    pub params: Value,
}

/// The document went away before it answered, unlike a page exception.
#[derive(Debug, thiserror::Error)]
#[error("CDP {method} failed (-32000): {message}")]
pub(super) struct ContextGone {
    method: String,
    message: String,
}

enum Outcome {
    Result(Value),
    Error { code: i64, message: String },
    Undecodable(String),
}

fn decode(text: &str) -> Result<Value, String> {
    // Ordinary replies fit serde's recursion limit. Only count the nesting
    // of a reply that does not.
    serde_json::from_str(text).or_else(|_| {
        let (mut depth, mut deepest, mut quoted, mut escaped) = (0usize, 0usize, false, false);
        for byte in text.bytes() {
            match byte {
                _ if escaped => escaped = false,
                b'\\' if quoted => escaped = true,
                b'"' => quoted = !quoted,
                b'{' | b'[' if !quoted => {
                    depth += 1;
                    deepest = deepest.max(depth);
                }
                b'}' | b']' if !quoted => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
        if deepest > MAX_NESTING {
            return Err(format!("it nests {deepest} levels deep"));
        }
        let mut json = serde_json::Deserializer::from_str(text);
        json.disable_recursion_limit();
        Value::deserialize(&mut json).map_err(|e| e.to_string())
    })
}

/// Chromium writes `id` first, which names the caller of a bad reply.
fn leading_id(text: &str) -> Option<u64> {
    let digits = text.strip_prefix("{\"id\":")?;
    let end = digits.find(|c: char| !c.is_ascii_digit())?;
    digits[..end].parse().ok()
}

struct Shared {
    /// `None` once the socket closed.
    pending: StdMutex<Option<HashMap<u64, oneshot::Sender<Outcome>>>>,
    events: broadcast::Sender<CdpEvent>,
    pages: Pages,
}

impl Shared {
    fn take(&self, id: u64) -> Option<oneshot::Sender<Outcome>> {
        self.pending.lock().unwrap().as_mut()?.remove(&id)
    }

    fn close(&self) {
        // Dropping the senders wakes every waiting caller.
        *self.pending.lock().unwrap() = None;
        self.pages.clear();
    }

    fn receive(&self, text: &str) {
        let mut frame = match decode(text) {
            Ok(frame) => frame,
            Err(reason) => {
                if let Some(reply) = leading_id(text).and_then(|id| self.take(id)) {
                    let _ = reply.send(Outcome::Undecodable(reason));
                }
                return;
            }
        };
        if let Some(id) = frame["id"].as_u64() {
            if let Some(reply) = self.take(id) {
                let _ = reply.send(match frame.get("error") {
                    Some(error) => Outcome::Error {
                        code: error["code"].as_i64().unwrap_or_default(),
                        message: error["message"].as_str().unwrap_or("unknown").to_owned(),
                    },
                    None => Outcome::Result(frame["result"].take()),
                });
            }
        } else if let Some(method) = frame["method"].as_str() {
            let event = CdpEvent {
                method: method.to_owned(),
                session_id: frame["sessionId"].as_str().map(str::to_owned),
                params: frame["params"].take(),
            };
            // Applied in wire order, before any later reply is delivered.
            self.pages.event(&event);
            let _ = self.events.send(event);
        }
    }
}

async fn read(mut socket: SplitStream<Socket>, shared: Arc<Shared>) {
    while let Some(Ok(frame)) = socket.next().await {
        match frame {
            Message::Text(text) => shared.receive(&text),
            Message::Close(_) => break,
            _ => {}
        }
    }
    shared.close();
}

/// Removes the reply slot when a caller stops waiting.
struct Pending<'a>(&'a Shared, u64, oneshot::Receiver<Outcome>);

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        self.0.take(self.1);
    }
}

pub struct CdpConnection {
    writer: Mutex<SplitSink<Socket, Message>>,
    shared: Arc<Shared>,
    next_id: AtomicU64,
    attaching: Mutex<()>,
    reader: tokio::task::JoinHandle<()>,
}

impl Drop for CdpConnection {
    fn drop(&mut self) {
        self.reader.abort();
        self.shared.close();
    }
}

/// Whether the browser answered the upgrade with 403: a person declined its
/// remote-debugging prompt.
pub(super) fn declined(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<tungstenite::Error>(),
        Some(tungstenite::Error::Http(response)) if response.status() == 403
    )
}

impl CdpConnection {
    pub async fn connect(ws_url: &str) -> anyhow::Result<Self> {
        Self::connect_within(ws_url, CONNECT_TIMEOUT).await
    }

    pub(super) async fn connect_within(ws_url: &str, limit: Duration) -> anyhow::Result<Self> {
        validate_loopback_ws_url(ws_url).map_err(anyhow::Error::msg)?;
        let config = WebSocketConfig {
            max_frame_size: Some(MAX_MESSAGE_BYTES),
            max_message_size: Some(MAX_MESSAGE_BYTES),
            ..Default::default()
        };
        let dial = tokio_tungstenite::connect_async_with_config(ws_url, Some(config), true);
        let (socket, _) = tokio::time::timeout(limit, dial).await??;
        let (writer, reader) = socket.split();
        let shared = Arc::new(Shared {
            pending: StdMutex::new(Some(HashMap::new())),
            events: broadcast::channel(256).0,
            pages: Pages::default(),
        });
        Ok(Self {
            writer: Mutex::new(writer),
            reader: tokio::spawn(read(reader, shared.clone())),
            shared,
            next_id: AtomicU64::new(1),
            attaching: Mutex::new(()),
        })
    }

    pub fn is_closed(&self) -> bool {
        self.shared.pending.lock().unwrap().is_none()
    }

    pub(super) fn pages(&self) -> &Pages {
        &self.shared.pages
    }

    /// Events sent before a reply are queued by the time its call returns.
    pub(super) fn subscribe(&self) -> broadcast::Receiver<CdpEvent> {
        self.shared.events.subscribe()
    }

    /// The one flattened session this connection keeps for a page target.
    pub(super) async fn page_session(&self, target: &str) -> anyhow::Result<String> {
        if let Some(session) = self.pages().session(target) {
            return Ok(session);
        }
        let _attaching = self.attaching.lock().await;
        if let Some(session) = self.pages().session(target) {
            return Ok(session);
        }
        let params = json!({"targetId":target, "flatten":true});
        let reply = self.call(None, "Target.attachToTarget", params).await?;
        let session = reply["sessionId"].as_str().unwrap_or_default().to_owned();
        self.pages().register(target, &session);
        let _ = self
            .call_with_timeout(Some(&session), "Page.enable", json!({}), SUBSCRIBE_TIMEOUT)
            .await;
        Ok(session)
    }

    /// Send one command and return its `result`.
    pub async fn call(
        &self,
        session: Option<&str>,
        method: &str,
        params: Value,
    ) -> anyhow::Result<Value> {
        self.call_with_timeout(session, method, params, CALL_TIMEOUT)
            .await
    }

    pub async fn call_with_timeout(
        &self,
        session: Option<&str>,
        method: &str,
        params: Value,
        limit: Duration,
    ) -> anyhow::Result<Value> {
        let pending = self.send(session, method, params).await?;
        Self::reply(pending, method, limit).await
    }

    /// Stop waiting when the command opens a dialog, which blocks the reply
    /// until the dialog is handled. The command itself is always sent.
    pub(super) async fn call_until_dialog(
        &self,
        target: &str,
        session: &str,
        method: &str,
        params: Value,
    ) -> Result<anyhow::Result<Value>, Dialog> {
        let pending = match self.send(Some(session), method, params).await {
            Ok(pending) => pending,
            Err(error) => return Ok(Err(error)),
        };
        tokio::select! {
            reply = Self::reply(pending, method, CALL_TIMEOUT) => Ok(reply),
            dialog = self.pages().dialog_opened(target) => Err(dialog),
        }
    }

    async fn send(
        &self,
        session: Option<&str>,
        method: &str,
        params: Value,
    ) -> anyhow::Result<Pending<'_>> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (reply, receiver) = oneshot::channel();
        match self.shared.pending.lock().unwrap().as_mut() {
            Some(pending) => pending.insert(id, reply),
            None => anyhow::bail!("CDP socket closed before {method}"),
        };
        let pending = Pending(&self.shared, id, receiver);
        let mut command = json!({"id":id, "method":method, "params":params});
        if let Some(session) = session {
            command["sessionId"] = json!(session);
        }
        let message = Message::Text(command.to_string());
        self.writer.lock().await.send(message).await?;
        Ok(pending)
    }

    async fn reply(
        mut pending: Pending<'_>,
        method: &str,
        limit: Duration,
    ) -> anyhow::Result<Value> {
        match tokio::time::timeout(limit, &mut pending.2).await {
            Err(_) => anyhow::bail!("CDP {method} timed out after {limit:?}"),
            Ok(Err(_)) => anyhow::bail!("CDP socket closed during {method}"),
            Ok(Ok(Outcome::Result(value))) => Ok(value),
            Ok(Ok(Outcome::Undecodable(reason))) => {
                anyhow::bail!("CDP {method} reply could not be decoded: {reason}")
            }
            Ok(Ok(Outcome::Error { code, message })) => {
                if matches!(
                    message.trim_end_matches('.'),
                    "Execution context was destroyed" | "Inspected target navigated or closed"
                ) {
                    let method = method.to_owned();
                    return Err(ContextGone { method, message }.into());
                }
                anyhow::bail!("CDP {method} failed ({code}): {message}")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::mock_cdp::{MockCdpServer, MockEvent, MockReply};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn only_loopback_websockets_are_dialed() {
        for (url, accepted) in [
            ("ws://127.0.0.1:9222/devtools/browser/abc", true),
            ("ws://localhost:9222/devtools/browser/abc", true),
            ("ws://[::1]:9222/devtools/browser/abc", true),
            ("wss://127.0.0.1:9222/devtools/browser/abc", false),
            ("http://127.0.0.1:9222/json", false),
            ("ws://10.0.0.5:9222/devtools/browser/abc", false),
            ("ws://127.0.0.1.evil.test:9222/x", false),
            ("ws://127.0.0.1@evil.test/x", false),
            ("ws://user:pass@127.0.0.1/x", false),
            ("ws://[fe80::1]:9222/x", false),
            ("", false),
        ] {
            assert_eq!(validate_loopback_ws_url(url).is_ok(), accepted, "{url}");
        }
    }

    #[test]
    fn the_policy_allows_only_tab_commands() {
        assert!(TAB_METHODS.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(CdpMethodPolicy::allows("Runtime.evaluate"));
        for method in [
            "Browser.close",
            "Browser.setDownloadBehavior",
            "DOM.setFileInputFiles",
            "Debugger.enable",
            "Fetch.enable",
            "Network.getCookies",
            "Page.addScriptToEvaluateOnNewDocument",
            "Storage.getCookies",
            "Target.attachToTarget",
            "Target.createTarget",
            "runtime.evaluate",
        ] {
            assert!(!CdpMethodPolicy::allows(method), "{method}");
        }
    }

    #[tokio::test]
    async fn only_a_403_answer_to_the_handshake_is_a_refusal() {
        for (answer, refused) in [
            ("HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n", true),
            ("HTTP/1.1 500 Error\r\nContent-Length: 0\r\n\r\n", false),
            ("", false),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let _ = stream.read(&mut [0; 1024]).await;
                let _ = stream.write_all(answer.as_bytes()).await;
            });
            let dialed = CdpConnection::connect(&format!("ws://127.0.0.1:{port}/x")).await;
            assert_eq!(declined(&dialed.err().unwrap()), refused, "{answer}");
        }
    }

    async fn dial(
        reply: impl Fn(&str) -> MockReply + Send + Sync + 'static,
    ) -> (MockCdpServer, CdpConnection) {
        let server = MockCdpServer::start(Arc::new(move |call| reply(&call.method))).await;
        let conn = CdpConnection::connect(&server.ws_url()).await.unwrap();
        (server, conn)
    }

    #[tokio::test]
    async fn an_abandoned_call_releases_its_reply_slot() {
        let (_server, conn) = dial(|_| MockReply::hang()).await;
        let waiting =
            |conn: &CdpConnection| conn.shared.pending.lock().unwrap().as_ref().unwrap().len();
        {
            let mut call = Box::pin(conn.call(None, "Runtime.evaluate", json!({})));
            assert!(futures_util::poll!(&mut call).is_pending());
            assert_eq!(waiting(&conn), 1);
        }
        assert_eq!(waiting(&conn), 0);
    }

    #[tokio::test]
    async fn a_reply_too_deep_to_decode_fails_only_its_own_call() {
        let nested = |levels: usize| "[".repeat(levels) + &"]".repeat(levels);
        // The reply object itself is one level.
        let (_server, conn) = dial(move |method| match method {
            "DOM.getDocument" => MockReply::raw(nested(MAX_NESTING)),
            "DOM.describeNode" => MockReply::raw(nested(MAX_NESTING - 1)),
            _ => MockReply::method_not_found(method),
        })
        .await;
        let call = |method| conn.call(None, method, json!({}));
        let error = call("DOM.getDocument").await.unwrap_err().to_string();
        assert!(error.contains("could not be decoded"), "{error}");
        assert!(call("DOM.describeNode").await.unwrap().is_array());
        let error = call("Page.enable").await.unwrap_err().to_string();
        assert!(error.contains("CDP Page.enable failed (-32601)"), "{error}");
    }

    #[test]
    fn nesting_ignores_brackets_inside_strings() {
        let text = format!(
            r#"{{"id":42,"result":["{}\""]}}"#,
            "[".repeat(MAX_NESTING * 2)
        );
        assert!(decode(&text).is_ok());
        assert_eq!(leading_id(&text), Some(42));
        assert_eq!(leading_id(r#"{"method":"DOM.childNodeInserted"}"#), None);
    }

    #[tokio::test]
    async fn events_before_a_reply_are_queued_when_its_call_returns() {
        let (_server, conn) = dial(|_| {
            let event = |session: Option<&str>| MockEvent {
                method: "Thing.happened".into(),
                session_id: session.map(Into::into),
                params: json!({}),
            };
            MockReply::ok(json!({})).with_events(vec![event(None), event(Some("child"))])
        })
        .await;
        let mut events = conn.subscribe();
        conn.call(None, "Emitter.go", json!({})).await.unwrap();
        assert_eq!(events.try_recv().unwrap().session_id, None);
        let second = events.try_recv().unwrap();
        assert_eq!(second.session_id.as_deref(), Some("child"));
        assert!(events.try_recv().is_err());
    }

    /// Accept one connection and hand its socket to `serve`.
    async fn raw<F>(serve: impl FnOnce(WebSocketStream<TcpStream>) -> F) -> CdpConnection
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/x", listener.local_addr().unwrap());
        let accept = async {
            let (stream, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_async(stream).await.unwrap()
        };
        let (socket, conn) = tokio::join!(accept, CdpConnection::connect(&url));
        tokio::spawn(serve(socket));
        conn.unwrap()
    }

    #[tokio::test]
    async fn out_of_order_replies_reach_their_own_callers() {
        let conn = raw(|mut ws| async move {
            let mut ids = Vec::new();
            while ids.len() < 2 {
                let text = ws.next().await.unwrap().unwrap().into_text().unwrap();
                let call: Value = serde_json::from_str(&text).unwrap();
                ids.push(call["id"].as_u64().unwrap());
            }
            for id in ids.iter().rev() {
                let reply = json!({"id":id, "result":id}).to_string();
                ws.send(Message::Text(reply)).await.unwrap();
            }
        })
        .await;
        let (first, second) = tokio::join!(
            conn.call(None, "First.call", json!({})),
            conn.call(None, "Second.call", json!({})),
        );
        assert_eq!((first.unwrap(), second.unwrap()), (json!(1), json!(2)));
    }

    #[tokio::test]
    async fn a_closed_socket_fails_waiting_and_later_calls() {
        let conn = raw(|mut ws| async move {
            let _ = ws.next().await;
            let _ = ws.close(None).await;
        })
        .await;
        for _ in 0..2 {
            let error = conn
                .call(None, "Never.replies", json!({}))
                .await
                .unwrap_err();
            assert!(error.to_string().contains("socket closed"), "{error}");
        }
        assert!(conn.is_closed());
    }

    #[tokio::test]
    async fn an_oversized_message_closes_the_socket_before_it_is_read() {
        use tungstenite::protocol::frame::{
            coding::{Data, OpCode},
            Frame,
        };
        let header = raw(|mut ws| async move {
            let _ = ws.next().await;
            // Announce a frame above the bound and never send its payload.
            let mut header = vec![0x81, 127];
            header.extend_from_slice(&(MAX_MESSAGE_BYTES as u64 + 1).to_be_bytes());
            ws.get_mut().write_all(&header).await.unwrap();
            let _ = ws.next().await;
        });
        let fragments = raw(|mut ws| async move {
            let _ = ws.next().await;
            let half = vec![b' '; MAX_MESSAGE_BYTES / 2 + 1];
            for (opcode, last) in [(Data::Text, false), (Data::Continue, true)] {
                let frame = Frame::message(half.clone(), OpCode::Data(opcode), last);
                if ws.send(Message::Frame(frame)).await.is_err() {
                    return;
                }
            }
            let _ = ws.next().await;
        });
        for conn in [header.await, fragments.await] {
            let error = conn
                .call(None, "DOM.getDocument", json!({}))
                .await
                .unwrap_err();
            assert!(error.to_string().contains("socket closed"), "{error}");
        }
    }
}
