// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The full tool registry over stdio, and the registry side of a daemon
//! connection.

use std::sync::Arc;

use cua_driver_core::daemon::{
    DaemonClientKind, DaemonRequest, DaemonResponse, ToolObservationOrigin,
};
use cua_driver_core::mcp_wire::ProtocolSession;
use cua_driver_core::protocol::{Request, Response};
use cua_driver_core::server::{
    observe_session_started, observe_tool_completed, tool_observation_timer, StdioExecutionPath,
};
use cua_driver_core::session::SessionTransport;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};

use crate::sdk_adapter::SdkAdapter;

/// Run stdio MCP over a runtime this process owns, with the full registry.
///
/// The runtime lives exactly as long as stdin: EOF ends every observed public
/// session, drains admitted work through `shutdown`, and releases process
/// ownership before returning.
pub async fn serve_registry(
    driver: Arc<cua_driver_sdk::CuaDriver>,
    text_only: bool,
) -> anyhow::Result<()> {
    let direct = DirectTransport::open(driver).await?;
    let sdk = direct.sdk.clone();
    let mut reader = BufReader::new(tokio::io::stdin());
    let mut writer = tokio::io::BufWriter::new(tokio::io::stdout());
    let mut line = String::new();
    let mut session_observed = false;
    let mut protocol_session = ProtocolSession::default();

    loop {
        line.clear();
        if reader.read_line(&mut line).await? == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Request>(trimmed) {
            Err(error) => {
                tracing::error!("JSON parse error: {error}");
                Response::parse_error()
            }
            Ok(request) if request.is_notification() => continue,
            Ok(request) => {
                if let Err(response) = protocol_session.validate(&request) {
                    write_response(&mut writer, &response).await?;
                    continue;
                }
                let initialize_metadata = (!session_observed)
                    .then(|| request.initialize_metadata())
                    .flatten();
                let response = direct.call(request, text_only).await;
                if let Some(metadata) = initialize_metadata {
                    observe_session_started(metadata);
                    session_observed = true;
                }
                response
            }
        };
        write_response(&mut writer, &response).await?;
    }

    sdk.shutdown().await.map_err(anyhow::Error::msg)
}

fn serialize(response: &Response) -> String {
    serde_json::to_string(response).unwrap_or_else(|error| {
        format!(
            r#"{{"jsonrpc":"2.0","id":null,"error":{{"code":-32603,"message":"serialize error: {error}"}}}}"#
        )
    })
}

async fn write_response(
    writer: &mut (impl AsyncWrite + Unpin),
    response: &Response,
) -> std::io::Result<()> {
    let mut line = serialize(response);
    line.push('\n');
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await
}

#[derive(Clone, Copy)]
pub(crate) enum Registry {
    Mcp { text_only: bool },
    Cli,
}

/// The canonical registry behind one stdio connection. Every request gets
/// this connection's session identity and observations. Dropping it ends
/// the sessions the connection created.
pub(crate) struct DirectTransport {
    pub sdk: Arc<SdkAdapter>,
    session: String,
}

impl DirectTransport {
    pub async fn open(driver: Arc<cua_driver_sdk::CuaDriver>) -> anyhow::Result<Self> {
        // Direct stdio is an action endpoint just like `serve`; enforce the same
        // admin lock, bounded-manifest approval/expiry, and legacy-approval
        // consistency before the first request can be read.
        cua_driver_core::authorization::validate_startup_authorization()?;
        cua_driver_core::policy::validate_configured_policy()?;
        Ok(Self::from_adapter(SdkAdapter::load(driver).await?))
    }

    /// Attach a fresh transport session to an already-loaded daemon adapter.
    pub fn from_adapter(sdk: Arc<SdkAdapter>) -> Self {
        Self::attach(sdk, "mcp")
    }

    pub fn attach(sdk: Arc<SdkAdapter>, transport: &str) -> Self {
        let session = format!("{transport}-{}", uuid::Uuid::new_v4());
        Self { sdk, session }
    }

    /// The connection's transport session id.
    pub fn transport(&self) -> &str {
        &self.session
    }

    /// Run one admitted request as a call on this connection.
    pub async fn call(&self, mut request: Request, text_only: bool) -> Response {
        let sdk = &self.sdk;
        if text_only {
            cua_driver_core::text_only::prepare_tool_call(&mut request, sdk.inventory());
        }
        apply_direct_session_identity(&mut request, &self.session);
        let id = request.id.clone().unwrap_or_default();
        let admitted = match cua_driver_core::server::admit_request(request, id, sdk.as_ref()) {
            Ok(admitted) => admitted,
            Err(response) => return response,
        };
        let request = admitted.request();
        let timer = tool_observation_timer(
            request,
            |name| sdk.is_known_tool(name),
            StdioExecutionPath::DirectDaemon,
        );
        let mut response = admitted.dispatch(Some(&self.session)).await;
        if text_only {
            cua_driver_core::text_only::strip_images(&mut response);
        }
        if let Some(timer) = timer {
            let outcome = timer.finish(&response);
            observe_tool_completed(outcome, SessionTransport::McpStdio);
        }
        response
    }

    /// The daemon owns admission, tool observations, the session and all
    /// authorization. No client-supplied identity can reach the dispatcher.
    pub(crate) async fn daemon_call(&self, mut request: Request, registry: Registry) -> Response {
        let text_only = matches!(registry, Registry::Mcp { text_only: true });
        let id = request.id.clone().unwrap_or_default();
        let inventory = self.sdk.inventory();
        if text_only {
            cua_driver_core::text_only::prepare_tool_call(&mut request, inventory);
        }
        let Ok(mut call) = request.tool_call() else {
            return Response::error(id, -32602, "Invalid tool call");
        };
        cua_driver_contract::window_id::normalize_window_id_args(&mut call.args);
        let cli = matches!(registry, Registry::Cli);
        // Match released CLI ownership: explicit labels persist across
        // processes, anonymous calls have a disposable connection owner.
        let named = cli
            && call
                .args
                .get("session")
                .and_then(Value::as_str)
                .is_some_and(|name| !name.is_empty() && name != "default");
        let owner = if named { "cli-explicit" } else { &self.session };
        let result = crate::dispatch::invoke_daemon_tool(
            &self.sdk,
            DaemonRequest {
                name: Some(call.name.clone()),
                args: Some(call.args),
                session_id: Some(owner.to_owned()),
                observation_origin: Some(if cli {
                    ToolObservationOrigin::Direct
                } else {
                    ToolObservationOrigin::McpProxy
                }),
                client_kind: cli.then_some(DaemonClientKind::Cli),
                ..DaemonRequest::new("call")
            },
        )
        .await;
        if cli {
            // DirectTransport::drop owns anonymous cleanup. An ordinary
            // CLI exits after its receipt, but a persistent caller can use
            // more than one command without hitting its own tombstone.
            return if result.ok {
                Response::ok(id, result.result.unwrap_or_default())
            } else {
                Response::error(
                    id,
                    i64::from(result.exit_code.unwrap_or(1)),
                    result.error.unwrap_or_default(),
                )
            };
        }
        let mut reply = match tool_result(inventory, &call.name, result) {
            Ok(result) => Response::ok(id, result),
            Err(error) => Response::error(id, -32603, error),
        };
        if text_only {
            cua_driver_core::text_only::strip_images(&mut reply);
        }
        reply
    }
}

impl Drop for DirectTransport {
    fn drop(&mut self) {
        self.sdk.end_transport_sessions(&self.session);
    }
}

/// Mark a tool call as made on one connection. It acts for its own `session`
/// label, else for the connection.
pub(crate) fn apply_direct_session_identity(request: &mut Request, transport_session: &str) {
    if let Some(arguments) = request
        .params
        .as_mut()
        .and_then(|params| params.get_mut("arguments"))
    {
        cua_driver_core::tool_args::apply_session_identity(arguments, Some(transport_session));
    }
}

/// Shape a daemon response as the `CallTool.Result` an MCP client receives.
///
/// A failed call is a tool result with `isError`, not a JSON-RPC error: the
/// request reached the tool. Every branch leaves through the boundary direct
/// dispatch uses, so the tool's `outputSchema` holds for all of them.
fn tool_result(inventory: &Value, name: &str, response: DaemonResponse) -> Result<Value, String> {
    use cua_driver_core::mcp_result;
    let result = if response.ok {
        response
            .result
            .unwrap_or_else(|| json!({"content": [], "isError": false}))
    } else {
        let message = response.error.unwrap_or("daemon reported failure".into());
        let exit_code = response.exit_code.unwrap_or(1);
        mcp_result::tool_error_result(message, json!({ "exit_code": exit_code }))
    };
    let mut tools = inventory["tools"].as_array().into_iter().flatten();
    let schema = tools
        .find(|tool| tool["name"] == name)
        .and_then(|tool| tool.get("outputSchema"));
    mcp_result::conforming_proxy_tool_result(name, result, schema)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn click(response: DaemonResponse) -> Value {
        let inventory = json!({"tools": [{
            "name": "click",
            "outputSchema": cua_driver_contract::advertised_tool_output_schema("click"),
        }]});
        tool_result(&inventory, "click", response).unwrap()
    }

    #[test]
    fn a_failed_daemon_call_is_a_tool_error_with_its_exit_code() {
        let result = click(DaemonResponse::err("missing required field `pid`", 64));
        assert_eq!(result["isError"], true);
        assert_eq!(result["content"][0]["text"], "missing required field `pid`");
        assert_eq!(result["structuredContent"]["exit_code"], 64);
        // Strict clients check the payload against the tool's `outputSchema`
        // and accept it only with this marker.
        assert_eq!(
            result["structuredContent"]["code"],
            cua_driver_core::TOOL_INVOCATION_FAILED_CODE
        );
    }

    #[test]
    fn a_daemon_success_must_match_the_output_schema() {
        let clicked = json!({
            "content": [{ "type": "text", "text": "clicked" }],
            "isError": false,
            "structuredContent": {
                "effect": "confirmed",
                "route": "accessibility",
                "delivery": { "mode": "background" },
                "evidence": [{ "kind": "value_readback" }],
            },
        });
        assert_eq!(click(DaemonResponse::ok(clicked.clone())), clicked);

        let empty = click(DaemonResponse {
            ok: true,
            result: None,
            error: None,
            exit_code: None,
        });
        assert_eq!(empty["isError"], true);
        assert_eq!(
            empty["structuredContent"]["code"],
            cua_driver_core::mcp_result::TOOL_OUTPUT_INVALID_CODE
        );
    }
}
