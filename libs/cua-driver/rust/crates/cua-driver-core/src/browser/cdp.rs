// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One DevTools WebSocket, and what its ordered events say about each attached
//! page. A reader task routes replies to callers by id. Only literal loopback
//! endpoints are accepted.

use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{broadcast, oneshot, watch, Mutex as AsyncMutex};
use tokio::time::{timeout, timeout_at, Instant};
use tokio_tungstenite::tungstenite::{self, protocol::WebSocketConfig, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub(super) const CALL_TIMEOUT: Duration = Duration::from_secs(20);
pub(super) const DIAL_TIMEOUT: Duration = Duration::from_secs(10);
/// A renderer stopped by a dialog nobody has seen cannot answer Page.enable.
const SUBSCRIBE_TIMEOUT: Duration = Duration::from_millis(750);
const SETTLE: Duration = Duration::from_secs(4);
const MAX_DISCOVERY_BYTES: usize = 256 * 1024;
// Chromium sends each reply as one frame.
const MAX_MESSAGE_BYTES: usize = 64 * 1024 * 1024;
// A full DOM reply nests two levels per element and Chromium stops at 300.
const MAX_NESTING: usize = 512;

/// The commands a caller may send to a tab: no target management, network
/// interception, storage, debugger, file input or downloads.
pub struct CdpMethodPolicy;

impl CdpMethodPolicy {
    pub fn allows(method: &str) -> bool {
        let (domain, command) = method.split_once('.').unwrap_or_default();
        let commands = match domain {
            "Accessibility" => {
                "getAXNodeAndAncestors getChildAXNodes getFullAXTree getPartialAXTree \
                 getRootAXNode queryAXTree"
            }
            "DOM" => {
                "describeNode disable discardSearchResults enable focus getAttributes getBoxModel \
                 getContentQuads getDocument getFrameOwner getNodeForLocation getOuterHTML \
                 getSearchResults performSearch pushNodesByBackendIdsToFrontend querySelector \
                 querySelectorAll requestChildNodes requestNode resolveNode scrollIntoViewIfNeeded"
            }
            "Emulation" => "resetPageScaleFactor setEmulatedMedia setPageScaleFactor",
            "Input" => {
                "dispatchKeyEvent dispatchMouseEvent dispatchTouchEvent imeSetComposition insertText"
            }
            "Page" => {
                "bringToFront captureScreenshot getFrameTree getLayoutMetrics \
                 getNavigationHistory handleJavaScriptDialog navigate navigateToHistoryEntry reload"
            }
            "Runtime" => "callFunctionOn evaluate getProperties releaseObject releaseObjectGroup",
            _ => return false,
        };
        commands.split(' ').any(|allowed| allowed == command)
    }
}

/// Whether a command a caller sends to a page acts on it. Reads do not, nor
/// does letting go of a key, button or touch that is already down.
pub(crate) fn acts_on_page(method: &str, params: &Value) -> bool {
    let kind = params["type"].as_str().unwrap_or_default();
    match method {
        "Input.dispatchKeyEvent" => kind != "keyUp",
        "Input.dispatchMouseEvent" => kind != "mouseReleased",
        "Input.dispatchTouchEvent" => !matches!(kind, "touchEnd" | "touchCancel"),
        "Runtime.evaluate" => !super::is_internal_view_params(params),
        "Runtime.getProperties" | "Runtime.releaseObject" | "Runtime.releaseObjectGroup" => false,
        "DOM.focus" | "DOM.scrollIntoViewIfNeeded" => true,
        "Page.captureScreenshot"
        | "Page.getFrameTree"
        | "Page.getLayoutMetrics"
        | "Page.getNavigationHistory" => false,
        _ => !method.starts_with("Accessibility.") && !method.starts_with("DOM."),
    }
}

/// Whether a `browser_cdp` call shows its caller the page as it is now.
pub(crate) fn shows_page(args: &Value) -> bool {
    match args["method"].as_str().unwrap_or_default() {
        "Accessibility.getFullAXTree" | "Page.captureScreenshot" => true,
        "Runtime.evaluate" => super::is_internal_view_params(&args["params"]),
        _ => false,
    }
}

/// Accept only `ws://` to a literal loopback host, never `wss`, a remote
/// host or credentials that could hide one.
fn validate_loopback_ws_url(raw: &str) -> Result<(), String> {
    let url = url::Url::parse(raw).map_err(|e| format!("invalid endpoint URL {raw}: {e}"))?;
    let loopback = matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost"));
    if url.scheme() == "ws" && loopback && url.username().is_empty() && url.password().is_none() {
        Ok(())
    } else {
        Err(format!("endpoint {raw} is not a loopback ws:// address"))
    }
}

// ── Finding an endpoint over HTTP ───────────────────────────────────────

/// The WebSocket path of a Chromium browser endpoint, never a page's.
pub(super) fn browser_path(path: &str) -> Option<&str> {
    let id = path.strip_prefix("/devtools/browser/")?;
    let named = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
    (!id.is_empty() && id.bytes().all(named)).then_some(path)
}

pub(super) async fn browser_ws_url(port: u16) -> Option<String> {
    let version = get_json(port, "/json/version").await?;
    let url = url::Url::parse(version["webSocketDebuggerUrl"].as_str()?).ok()?;
    let path = browser_path(url.path())?;
    Some(format!("ws://127.0.0.1:{port}{path}"))
}

/// The inspector of a Node process, such as Electron's main process.
pub async fn node_inspector_ws_url(port: u16) -> Option<String> {
    let targets = get_json(port, "/json").await?;
    let node = targets.as_array()?.iter().find(|t| t["type"] == "node")?;
    let url = url::Url::parse(node["webSocketDebuggerUrl"].as_str()?).ok()?;
    Some(format!("ws://127.0.0.1:{port}{}", url.path()))
}

async fn get_json(port: u16, path: &str) -> Option<Value> {
    let exchange = async {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.ok()?;
        let request = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n");
        stream.write_all(request.as_bytes()).await.ok()?;
        let mut reply = Vec::new();
        // The server may keep the connection open, so the end of the JSON
        // value ends the reply.
        while reply.len() < MAX_DISCOVERY_BYTES && stream.read_buf(&mut reply).await.ok()? > 0 {
            let body = reply.windows(4).position(|part| part == b"\r\n\r\n");
            if let Some(json) = body.and_then(|at| serde_json::from_slice(&reply[at + 4..]).ok()) {
                return Some(json);
            }
        }
        None
    };
    timeout(Duration::from_secs(2), exchange).await.ok()?
}

// ── Attached pages ──────────────────────────────────────────────────────

/// An open dialog. Its message and URL are not kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Dialog {
    pub id: u64,
    pub kind: String,
}

/// A tab with the one flattened session its connection keeps for it.
pub(super) struct Page {
    pub session: String,
    /// Serializes commands to the tab, whichever caller sent them.
    pub turn: AsyncMutex<()>,
    state: watch::Sender<PageState>,
}

#[derive(Default)]
struct PageState {
    frame: String,
    nav_epoch: u64,
    /// Set while the main document is loading. Redirects share one budget.
    loading: Option<Instant>,
    dialog: Option<Dialog>,
    dialogs: u64,
    detached: bool,
}

impl PageState {
    /// Whether the event changed anything.
    fn update(&mut self, method: &str, p: &Value) -> bool {
        let main = p["frameId"].as_str() == Some(&self.frame);
        let deadline = || Some(Instant::now() + SETTLE);
        match method {
            "Page.frameRequestedNavigation" if main && p["disposition"] == "currentTab" => {
                self.loading = self.loading.or_else(deadline);
            }
            "Page.frameStartedNavigating" | "Page.frameStartedLoading" if main => {
                self.loading = self.loading.or_else(deadline);
            }
            "Page.frameNavigated" if p["frame"]["parentId"].is_null() => {
                self.frame = p["frame"]["id"].as_str().unwrap_or_default().to_owned();
                self.nav_epoch += 1;
                let restored = p["type"] == "BackForwardCacheRestore";
                self.loading = self.loading.or_else(deadline).filter(|_| !restored);
            }
            "Page.navigatedWithinDocument" if main => {
                self.nav_epoch += 1;
                self.loading = None;
            }
            "Page.frameStoppedLoading" if main => self.loading = None,
            "Page.domContentEventFired" => self.loading = None,
            "Page.javascriptDialogOpening" => {
                self.dialogs += 1;
                self.dialog = Some(Dialog {
                    id: self.dialogs,
                    kind: p["type"].as_str().unwrap_or("other").to_owned(),
                });
            }
            "Page.javascriptDialogClosed" => self.dialog = None,
            _ => return false,
        }
        true
    }
}

impl Page {
    fn new(target: &str, session: &str) -> Self {
        // Chromium uses the top frame id as the page target id.
        let frame = target.to_owned();
        Self {
            session: session.to_owned(),
            turn: AsyncMutex::default(),
            state: watch::Sender::new(PageState {
                frame,
                ..Default::default()
            }),
        }
    }

    fn event(&self, method: &str, params: &Value) {
        self.state
            .send_if_modified(|state| state.update(method, params));
    }

    fn detach(&self) {
        self.state.send_modify(|state| {
            state.detached = true;
            state.dialog = None;
        });
    }

    pub fn dialog(&self) -> Option<Dialog> {
        self.state.borrow().dialog.clone()
    }

    async fn dialog_opened(&self) -> Dialog {
        let mut state = self.state.subscribe();
        let open = state.wait_for(|state| state.dialog.is_some()).await;
        let dialog = open.ok().and_then(|state| state.dialog.clone());
        dialog.expect("the page keeps its own sender")
    }

    /// A handled dialog closes before its event may arrive.
    pub fn dialog_handled(&self, id: u64) {
        self.state
            .send_if_modified(|state| state.dialog.take_if(|open| open.id == id).is_some());
    }

    /// The generation of the document, unless the tab closed.
    pub fn epoch(&self) -> Option<u64> {
        let state = self.state.borrow();
        (!state.detached).then_some(state.nav_epoch)
    }

    /// Wait while the main document is loading, then return its generation.
    /// After a command lost its document, `interrupted_at` is the generation
    /// it ran in and a new one is awaited.
    pub async fn settled(&self, interrupted_at: Option<u64>) -> Option<u64> {
        let end = Instant::now() + SETTLE;
        let mut state = self.state.subscribe();
        loop {
            let until = match &*state.borrow_and_update() {
                now if now.detached || now.dialog.is_some() => break,
                now => match now.loading {
                    Some(deadline) => end.min(deadline),
                    None if interrupted_at == Some(now.nav_epoch) => end,
                    None => break,
                },
            };
            if timeout_at(until, state.changed()).await.is_err() {
                break;
            }
        }
        self.epoch()
    }
}

// ── The connection ──────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub(super) struct CdpEvent {
    pub method: String,
    pub session_id: Option<String>,
    pub params: Value,
}

/// Why a command has no result.
#[derive(Debug, thiserror::Error)]
pub enum CdpError {
    #[error("CDP {0} failed ({1}): {2}")]
    Refused(String, i64, String),
    #[error("{0}")]
    Lost(String),
    /// The person stopped the agent before the command was sent.
    #[error("{0}")]
    Stopped(String),
}

impl CdpError {
    /// The document went away before it answered, unlike a page exception.
    pub(super) fn document_gone(&self) -> bool {
        matches!(self, Self::Refused(_, _, message) if matches!(
            message.trim_end_matches('.'),
            "Execution context was destroyed" | "Inspected target navigated or closed"
        ))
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

/// A command waiting for its reply: its method and its caller.
type Waiting = (String, oneshot::Sender<Result<Value, CdpError>>);

/// What the reader task shares with callers.
struct Shared {
    /// `None` once the socket closed.
    pending: Mutex<Option<HashMap<u64, Waiting>>>,
    pages: Mutex<HashMap<String, Arc<Page>>>,
    events: broadcast::Sender<CdpEvent>,
}

impl Shared {
    fn take(&self, id: u64) -> Option<Waiting> {
        self.pending.lock().unwrap().as_mut()?.remove(&id)
    }

    fn close(&self) {
        // Dropping the senders wakes every waiting caller.
        *self.pending.lock().unwrap() = None;
        for (_, page) in self.pages.lock().unwrap().drain() {
            page.detach();
        }
    }

    fn receive(&self, text: &str) {
        let mut frame = match decode(text) {
            Ok(frame) => frame,
            Err(reason) => {
                if let Some((method, reply)) = leading_id(text).and_then(|id| self.take(id)) {
                    let error = format!("CDP {method} reply could not be decoded: {reason}");
                    let _ = reply.send(Err(CdpError::Lost(error)));
                }
                return;
            }
        };
        if let Some(id) = frame["id"].as_u64() {
            if let Some((method, reply)) = self.take(id) {
                let _ = reply.send(match frame.get("error") {
                    Some(error) => Err(CdpError::Refused(
                        method,
                        error["code"].as_i64().unwrap_or_default(),
                        error["message"].as_str().unwrap_or("unknown").to_owned(),
                    )),
                    None => Ok(frame["result"].take()),
                });
            }
        } else if let Some(method) = frame["method"].as_str() {
            let event = CdpEvent {
                method: method.to_owned(),
                session_id: frame["sessionId"].as_str().map(str::to_owned),
                params: frame["params"].take(),
            };
            // Applied in wire order, before any later reply is delivered.
            self.event(&event);
            let _ = self.events.send(event);
        }
    }

    fn event(&self, event: &CdpEvent) {
        let mut pages = self.pages.lock().unwrap();
        if let Some(session) = &event.session_id {
            if let Some(page) = pages.values().find(|page| page.session == *session) {
                page.event(&event.method, &event.params);
            }
        } else if event.method == "Target.detachedFromTarget" {
            pages.retain(|_, page| {
                let detached = event.params["sessionId"] == page.session.as_str();
                if detached {
                    page.detach();
                }
                !detached
            });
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

/// A command on its way. Dropping it removes its reply slot.
struct Sent<'a> {
    shared: &'a Shared,
    id: u64,
    method: &'a str,
    reply: oneshot::Receiver<Result<Value, CdpError>>,
}

impl Drop for Sent<'_> {
    fn drop(&mut self) {
        self.shared.take(self.id);
    }
}

impl Sent<'_> {
    async fn reply(mut self, limit: Duration) -> Result<Value, CdpError> {
        let method = self.method;
        match timeout(limit, &mut self.reply).await {
            Err(_) => Err(CdpError::Lost(format!(
                "CDP {method} timed out after {limit:?}"
            ))),
            Ok(Err(_)) => Err(CdpError::Lost(format!("CDP socket closed during {method}"))),
            Ok(Ok(result)) => result,
        }
    }
}

pub struct CdpConnection {
    writer: AsyncMutex<SplitSink<Socket, Message>>,
    shared: Arc<Shared>,
    next_id: AtomicU64,
    attaching: AsyncMutex<()>,
    reader: tokio::task::JoinHandle<()>,
}

impl Drop for CdpConnection {
    fn drop(&mut self) {
        self.reader.abort();
        self.shared.close();
    }
}

impl CdpConnection {
    pub async fn connect(ws_url: &str) -> anyhow::Result<Self> {
        Self::connect_within(ws_url, DIAL_TIMEOUT).await
    }

    pub(super) async fn connect_within(ws_url: &str, limit: Duration) -> anyhow::Result<Self> {
        validate_loopback_ws_url(ws_url).map_err(anyhow::Error::msg)?;
        let config = WebSocketConfig {
            max_frame_size: Some(MAX_MESSAGE_BYTES),
            max_message_size: Some(MAX_MESSAGE_BYTES),
            ..Default::default()
        };
        let dial = tokio_tungstenite::connect_async_with_config(ws_url, Some(config), true);
        let (socket, _) = timeout(limit, dial).await??;
        let (writer, reader) = socket.split();
        let shared = Arc::new(Shared {
            pending: Mutex::new(Some(HashMap::new())),
            pages: Mutex::default(),
            events: broadcast::channel(256).0,
        });
        Ok(Self {
            writer: AsyncMutex::new(writer),
            reader: tokio::spawn(read(reader, shared.clone())),
            shared,
            next_id: AtomicU64::new(1),
            attaching: AsyncMutex::default(),
        })
    }

    pub fn is_closed(&self) -> bool {
        self.shared.pending.lock().unwrap().is_none()
    }

    /// Events sent before a reply are queued by the time its call returns.
    pub(super) fn subscribe(&self) -> broadcast::Receiver<CdpEvent> {
        self.shared.events.subscribe()
    }

    /// The page of a CDP target, when it is attached.
    pub(super) fn attached(&self, target: &str) -> Option<Arc<Page>> {
        self.shared.pages.lock().unwrap().get(target).cloned()
    }

    /// The page of a CDP target, attached on first use.
    pub(super) async fn page(&self, target: &str) -> Result<Arc<Page>, CdpError> {
        if let Some(page) = self.attached(target) {
            return Ok(page);
        }
        let _attaching = self.attaching.lock().await;
        if let Some(page) = self.attached(target) {
            return Ok(page);
        }
        let params = json!({"targetId":target, "flatten":true});
        let reply = self.call(None, "Target.attachToTarget", params).await?;
        let session = reply["sessionId"].as_str().unwrap_or_default();
        let page = Arc::new(Page::new(target, session));
        {
            let mut pages = self.shared.pages.lock().unwrap();
            pages.insert(target.to_owned(), page.clone());
        }
        let _ = self
            .call_with_timeout(Some(session), "Page.enable", json!({}), SUBSCRIBE_TIMEOUT)
            .await;
        Ok(page)
    }

    /// Send one command to a page. Stops waiting when a dialog opens, which
    /// blocks the reply until it is handled. The command is sent for a caller,
    /// as in [`Self::call_for_caller`].
    pub(super) async fn call_until_dialog(
        &self,
        page: &Page,
        method: &str,
        params: Value,
    ) -> Result<Result<Value, CdpError>, Dialog> {
        let sent = self.send(Some(&page.session), method, params, true).await;
        let sent = match sent {
            Ok(sent) => sent,
            Err(error) => return Ok(Err(error)),
        };
        tokio::select! {
            reply = sent.reply(CALL_TIMEOUT) => Ok(reply),
            dialog = page.dialog_opened() => Err(dialog),
        }
    }

    /// Send a command the agent asked for. A double Escape holds it back up to
    /// the moment it is written, if it acts on the page.
    pub async fn call_for_caller(
        &self,
        session: Option<&str>,
        method: &str,
        params: Value,
        limit: Duration,
    ) -> Result<Value, CdpError> {
        let sent = self.send(session, method, params, true).await?;
        sent.reply(limit).await
    }

    /// Send one command of the driver's own, a read or cleanup, and return its
    /// `result`. A double Escape does not hold it back.
    pub async fn call(
        &self,
        session: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<Value, CdpError> {
        self.call_with_timeout(session, method, params, CALL_TIMEOUT)
            .await
    }

    pub async fn call_with_timeout(
        &self,
        session: Option<&str>,
        method: &str,
        params: Value,
        limit: Duration,
    ) -> Result<Value, CdpError> {
        let sent = self.send(session, method, params, false).await?;
        sent.reply(limit).await
    }

    async fn send<'a>(
        &'a self,
        session: Option<&str>,
        method: &'a str,
        params: Value,
        for_caller: bool,
    ) -> Result<Sent<'a>, CdpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (reply, receiver) = oneshot::channel();
        let shared = &*self.shared;
        match shared.pending.lock().unwrap().as_mut() {
            Some(pending) => pending.insert(id, (method.to_owned(), reply)),
            None => {
                let error = format!("CDP socket closed before {method}");
                return Err(CdpError::Lost(error));
            }
        };
        let sent = Sent {
            shared,
            id,
            method,
            reply: receiver,
        };
        let mut command = json!({"id":id, "method":method, "params":params});
        if let Some(session) = session {
            command["sessionId"] = json!(session);
        }
        let message = Message::Text(command.to_string());
        let mut writer = self.writer.lock().await;
        // Checked only now: the person may have stopped the agent while this
        // command waited for its turn.
        if for_caller {
            if let Err(stopped) = crate::desktop_state::check_abort() {
                if acts_on_page(method, &command["params"]) {
                    return Err(CdpError::Stopped(stopped.to_string()));
                }
            }
        }
        let written = writer.send(message).await;
        written.map_err(|error| CdpError::Lost(error.to_string()))?;
        Ok(sent)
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
        for method in [
            "Accessibility.getFullAXTree",
            "DOM.getDocument",
            "Runtime.evaluate",
        ] {
            assert!(CdpMethodPolicy::allows(method), "{method}");
        }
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
            "Runtime.",
            "Runtime",
            "",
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

    async fn serve(body: &'static str) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = stream.read(&mut [0; 1024]).await.unwrap();
            let (head, tail) = body.split_at(body.len() / 2);
            stream.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
            stream.write_all(head.as_bytes()).await.unwrap();
            stream.flush().await.unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
            stream.write_all(tail.as_bytes()).await.unwrap();
            // Keep the connection open, as an HTTP/1.1 server may.
            std::future::pending::<()>().await;
        });
        port
    }

    #[tokio::test]
    async fn discovery_ends_with_the_json_value_and_keeps_the_probed_port() {
        let port = serve(
            r#"[{"type":"page","webSocketDebuggerUrl":"ws://127.0.0.1:1/devtools/page/p"},
               {"type":"node","webSocketDebuggerUrl":"ws://192.0.2.1:9/abc"}]"#,
        )
        .await;
        assert_eq!(
            node_inspector_ws_url(port).await,
            Some(format!("ws://127.0.0.1:{port}/abc"))
        );
        let port = serve(
            r#"{"Browser":"Chrome/158", "webSocketDebuggerUrl":"ws://localhost:1/devtools/browser/b"}"#,
        )
        .await;
        assert_eq!(
            browser_ws_url(port).await,
            Some(format!("ws://127.0.0.1:{port}/devtools/browser/b"))
        );
    }

    fn event(page: &Page, method: &str, params: Value) {
        page.event(method, &params);
    }

    #[tokio::test(start_paused = true)]
    async fn a_command_waits_for_the_main_document_but_not_for_a_frame() {
        let page = Page::new("t", "s");
        event(
            &page,
            "Page.frameStartedLoading",
            json!({"frameId":"child"}),
        );
        assert_eq!(page.settled(None).await, Some(0));
        let start = Instant::now();
        event(&page, "Page.frameStartedLoading", json!({"frameId":"t"}));
        // A page that never finishes loading costs a bounded wait.
        assert_eq!(page.settled(None).await, Some(0));
        assert_eq!(start.elapsed(), SETTLE);
        event(&page, "Page.frameNavigated", json!({"frame":{"id":"t"}}));
        event(&page, "Page.domContentEventFired", json!({}));
        assert_eq!(page.settled(Some(0)).await, Some(1));
        assert_eq!(start.elapsed(), SETTLE);
    }

    #[tokio::test]
    async fn a_dialog_ends_every_wait_until_it_closes() {
        let page = Page::new("t", "s");
        event(&page, "Page.frameStartedLoading", json!({"frameId":"t"}));
        event(
            &page,
            "Page.javascriptDialogOpening",
            json!({"type":"alert"}),
        );
        assert_eq!(page.settled(None).await, Some(0));
        let open = page.dialog_opened().await;
        assert_eq!((open.id, open.kind.as_str()), (1, "alert"));
        event(&page, "Page.javascriptDialogClosed", json!({}));
        event(
            &page,
            "Page.javascriptDialogOpening",
            json!({"type":"prompt"}),
        );
        // Answering the first dialog must not hide the second.
        page.dialog_handled(open.id);
        assert_eq!(page.dialog().unwrap().kind, "prompt");
    }

    #[tokio::test]
    async fn a_detached_page_is_forgotten() {
        let (_server, conn) = dial(|method| match method {
            "Target.attachToTarget" => MockReply::ok(json!({"sessionId":"s"})),
            _ => MockReply::ok(json!({})),
        })
        .await;
        let page = conn.page("t").await.unwrap();
        assert_eq!(page.epoch(), Some(0));
        conn.shared.event(&CdpEvent {
            method: "Target.detachedFromTarget".into(),
            session_id: None,
            params: json!({"sessionId":"s"}),
        });
        assert_eq!(page.settled(Some(0)).await, None);
        assert!(!Arc::ptr_eq(&page, &conn.page("t").await.unwrap()));
    }
}
