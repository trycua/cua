//! MCP streamable HTTP: `POST /mcp` with a JSON-RPC body, answered with
//! `application/json` (no server-initiated stream, so `GET /mcp` is 405).
//!
//! `initialize` mints an `Mcp-Session-Id`; every other message must carry it
//! (400 without one; 404 for an unknown one, which tells the client to
//! re-initialize), and `DELETE /mcp` ends it. An optional bearer protects
//! the endpoint; the daemon serves it behind its own loopback check.
//!
//! A server runs for weeks and most clients never send `DELETE /mcp`, so a
//! session ends by itself once nothing used it for [`IDLE_TTL`], and at most
//! [`MAX_SESSIONS`] are open at once. An `initialize` over that answers 503
//! rather than ending a session in use.

use super::McpServer;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Session header.
pub const SESSION_HEADER: &str = "mcp-session-id";
/// Largest accepted request body (16 MiB).
pub const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
/// Most sessions open at once.
pub const MAX_SESSIONS: usize = 10_000;
/// How long a session lives without a request. Agents idle overnight.
pub const IDLE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// JSON-RPC server error: the session table is full.
const TOO_MANY_SESSIONS: i64 = -32000;

/// Open sessions, by id, with when each was last used.
struct Sessions {
    last_used: HashMap<String, Instant>,
    max: usize,
    idle_ttl: Duration,
}

impl Sessions {
    fn new(max: usize, idle_ttl: Duration) -> Self {
        Self {
            last_used: HashMap::new(),
            max,
            idle_ttl,
        }
    }

    /// Drops every session that ran out.
    fn expire(&mut self, now: Instant) {
        let ttl = self.idle_ttl;
        self.last_used
            .retain(|_, used| now.saturating_duration_since(*used) < ttl);
    }

    /// A new session, `None` while the table is full of live ones.
    fn open(&mut self, now: Instant) -> Option<String> {
        self.expire(now);
        if self.last_used.len() >= self.max {
            return None;
        }
        let id = format!("{:032x}", rand::random::<u128>());
        self.last_used.insert(id.clone(), now);
        Some(id)
    }

    /// Whether `id` is open; counts as a use.
    fn touch(&mut self, id: &str, now: Instant) -> bool {
        self.expire(now);
        self.last_used.get_mut(id).map(|used| *used = now).is_some()
    }

    /// Ends `id`; whether it was open.
    fn close(&mut self, id: &str, now: Instant) -> bool {
        self.expire(now);
        self.last_used.remove(id).is_some()
    }
}

#[derive(Clone)]
struct AppState {
    server: McpServer,
    bearer: Option<String>,
    sessions: Arc<Mutex<Sessions>>,
}

/// The `/mcp` router.
pub fn router(server: McpServer, bearer: Option<String>) -> axum::Router {
    router_with(server, bearer, Sessions::new(MAX_SESSIONS, IDLE_TTL))
}

fn router_with(server: McpServer, bearer: Option<String>, sessions: Sessions) -> axum::Router {
    let state = AppState {
        server,
        bearer,
        sessions: Arc::new(Mutex::new(sessions)),
    };
    axum::Router::new()
        .route(
            cua_proto::metadata::MCP_PATH,
            post(handle_post)
                .get(method_not_allowed)
                .delete(handle_delete),
        )
        .layer(axum::extract::DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(state)
}

/// Serves `router` on `listener` until the future is dropped.
pub async fn serve(
    server: McpServer,
    listener: tokio::net::TcpListener,
    bearer: Option<String>,
) -> std::io::Result<()> {
    axum::serve(listener, router(server, bearer)).await
}

fn authorized(state: &AppState, headers: &HeaderMap) -> bool {
    match &state.bearer {
        None => true,
        Some(token) => headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .is_some_and(|got| constant_time_eq(got.as_bytes(), token.as_bytes())),
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn session_of(headers: &HeaderMap) -> Option<&str> {
    headers.get(SESSION_HEADER).and_then(|v| v.to_str().ok())
}

fn rpc_error(status: StatusCode, id: Value, code: i64, message: &str) -> Response {
    (status, axum::Json(super::error(id, code, message))).into_response()
}

async fn method_not_allowed() -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        "this server sends no server-initiated stream",
    )
        .into_response()
}

async fn handle_delete(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !authorized(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let id = session_of(&headers).unwrap_or_default();
    let mut sessions = state.sessions.lock().expect("sessions");
    if sessions.close(id, Instant::now()) {
        StatusCode::NO_CONTENT.into_response()
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

async fn handle_post(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    if !authorized(&state, &headers) {
        return (StatusCode::UNAUTHORIZED, "missing or wrong bearer").into_response();
    }
    let message: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return rpc_error(
                StatusCode::BAD_REQUEST,
                Value::Null,
                super::codes::PARSE_ERROR,
                &e.to_string(),
            );
        }
    };
    let id = message.get("id").cloned().unwrap_or(Value::Null);
    if message.get("method").and_then(Value::as_str) == Some("initialize") {
        // The session opens once there is an answer to carry its id.
        let Some(answer) = state.server.handle(message).await else {
            return StatusCode::ACCEPTED.into_response();
        };
        let Some(session) = state
            .sessions
            .lock()
            .expect("sessions")
            .open(Instant::now())
        else {
            return rpc_error(
                StatusCode::SERVICE_UNAVAILABLE,
                id,
                TOO_MANY_SESSIONS,
                "too many open MCP sessions; end one with DELETE and try again",
            );
        };
        let session = HeaderValue::from_str(&session).expect("hex");
        return ([(SESSION_HEADER, session)], axum::Json(answer)).into_response();
    }
    let Some(session) = session_of(&headers) else {
        return rpc_error(
            StatusCode::BAD_REQUEST,
            id,
            super::codes::INVALID_REQUEST,
            "missing Mcp-Session-Id; initialize first",
        );
    };
    if !state
        .sessions
        .lock()
        .expect("sessions")
        .touch(session, Instant::now())
    {
        return (
            StatusCode::NOT_FOUND,
            "unknown Mcp-Session-Id; initialize again",
        )
            .into_response();
    }
    match state.server.handle(message).await {
        None => StatusCode::ACCEPTED.into_response(),
        Some(answer) => axum::Json(answer).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::{ToolBackend, ToolOutcome};
    use axum::body::Body;
    use serde_json::json;
    use tonic::codegen::Service;

    const HOUR: Duration = Duration::from_secs(3600);

    #[test]
    fn the_table_never_grows_past_its_cap() {
        let mut s = Sessions::new(3, HOUR);
        let now = Instant::now();
        let open: Vec<_> = (0..3).map(|_| s.open(now).unwrap()).collect();
        for _ in 0..100 {
            assert_eq!(s.open(now), None);
        }
        assert_eq!(s.last_used.len(), 3);
        assert!(open.iter().all(|id| s.touch(id, now)), "none was ended");
        assert!(s.close(&open[0], now));
        assert!(!s.close(&open[0], now));
        assert!(s.open(now).is_some(), "an ended session makes room");
    }

    #[test]
    fn an_idle_session_ends_and_makes_room() {
        let mut s = Sessions::new(2, HOUR);
        let start = Instant::now();
        let idle = s.open(start).unwrap();
        let used = s.open(start).unwrap();
        assert!(s.touch(&used, start + HOUR / 2));
        assert_eq!(s.open(start + HOUR - Duration::from_secs(1)), None);
        let new = s.open(start + HOUR).unwrap();
        assert!(!s.touch(&idle, start + HOUR));
        assert!(s.touch(&used, start + HOUR));
        assert!(s.touch(&new, start + HOUR));
        s.expire(start + HOUR * 2);
        assert!(s.last_used.is_empty());
    }

    struct NoTools;

    #[async_trait::async_trait]
    impl ToolBackend for NoTools {
        async fn call(&self, tool: &str, _: Value) -> ToolOutcome {
            ToolOutcome::error_message("not_found", tool)
        }
    }

    async fn send(
        app: &axum::Router,
        method: &str,
        session: Option<&str>,
        body: Value,
    ) -> Response {
        let mut req = http::Request::builder().method(method).uri("/mcp");
        if let Some(s) = session {
            req = req.header(SESSION_HEADER, s);
        }
        let req = req.body(Body::from(body.to_string())).unwrap();
        app.clone().call(req).await.unwrap()
    }

    #[tokio::test]
    async fn initialize_is_refused_while_every_session_is_live() {
        let app = router_with(
            McpServer::remote(Arc::new(NoTools)),
            None,
            Sessions::new(2, HOUR),
        );
        let init = json!({"jsonrpc": "2.0", "id": 5, "method": "initialize", "params": {}});
        let list = json!({"jsonrpc": "2.0", "id": 6, "method": "tools/list"});
        // One without an id gets no answer, so it takes no session either.
        for _ in 0..5 {
            let silent = json!({"jsonrpc": "2.0", "method": "initialize"});
            let r = send(&app, "POST", None, silent).await;
            assert_eq!(r.status(), StatusCode::ACCEPTED);
        }
        let mut ids = vec![];
        for _ in 0..2 {
            let r = send(&app, "POST", None, init.clone()).await;
            assert_eq!(r.status(), StatusCode::OK);
            ids.push(r.headers()[SESSION_HEADER].to_str().unwrap().to_string());
        }
        // Also when it names an open session.
        for session in [None, Some(ids[0].as_str())] {
            let r = send(&app, "POST", session, init.clone()).await;
            assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert!(!r.headers().contains_key(SESSION_HEADER));
            let body = axum::body::to_bytes(r.into_body(), 4096).await.unwrap();
            let body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["id"], 5);
            assert_eq!(body["error"]["code"], TOO_MANY_SESSIONS);
        }
        for id in &ids {
            let r = send(&app, "POST", Some(id), list.clone()).await;
            assert_eq!(r.status(), StatusCode::OK, "open sessions keep working");
        }
        let r = send(&app, "DELETE", Some(&ids[0]), Value::Null).await;
        assert_eq!(r.status(), StatusCode::NO_CONTENT);
        let r = send(&app, "POST", Some(&ids[0]), list).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        let r = send(&app, "POST", None, init).await;
        assert_eq!(r.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn a_session_that_ran_out_must_initialize_again() {
        let app = router_with(
            McpServer::remote(Arc::new(NoTools)),
            None,
            Sessions::new(1, Duration::ZERO),
        );
        let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}});
        for _ in 0..3 {
            let r = send(&app, "POST", None, init.clone()).await;
            assert_eq!(r.status(), StatusCode::OK);
            let id = r.headers()[SESSION_HEADER].to_str().unwrap().to_string();
            let list = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"});
            let r = send(&app, "POST", Some(&id), list).await;
            assert_eq!(r.status(), StatusCode::NOT_FOUND);
        }
    }
}
