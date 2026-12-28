// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `DriverService`: passthrough to the in-process cua-driver tool registry,
//! dispatched through cua-driver's own MCP handler so authorization and
//! argument handling match `/mcp` and `cua-driver mcp` exactly.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use cua_driver_core::protocol::Request as RpcRequest;
use cua_driver_core::server::{handle_request_with_transport_session, ToolProvider};
use cua_proto::env::v1::driver_service_server::{DriverService, DriverServiceServer};
use cua_proto::env::v1::tool_content::Content;
use cua_proto::env::v1::*;
use serde_json::{json, Value};
use tonic::{Code, Request, Response, Status};

use crate::auth::caller;
use crate::context::ServerContext;
use crate::error::status;

/// Limitation reported when no registry is linked.
pub const NO_REGISTRY: &str = "this cua-spacesd build has no cua-driver tool registry";

/// What a `CallSealedTool` envelope holds.
#[derive(serde::Deserialize)]
struct SealedCall {
    name: String,
    arguments: Value,
}

/// The gRPC service.
#[derive(Clone)]
pub struct DriverServiceImpl {
    tools: Option<Arc<dyn ToolProvider>>,
    /// Holds the key sealed calls are opened with.
    ctx: ServerContext,
}

impl DriverServiceImpl {
    /// Creates the service over an optional registry.
    pub fn new(tools: Option<Arc<dyn ToolProvider>>, ctx: ServerContext) -> Self {
        Self { tools, ctx }
    }

    /// Tonic server.
    pub fn into_server(self) -> DriverServiceServer<Self> {
        DriverServiceServer::new(self)
            .max_decoding_message_size(crate::config::MAX_MESSAGE_BYTES as usize)
            .max_encoding_message_size(64 * 1024 * 1024)
    }

    fn tools(&self) -> Result<&Arc<dyn ToolProvider>, Status> {
        self.tools
            .as_ref()
            .ok_or_else(|| crate::error::unsupported("driver", NO_REGISTRY))
    }

    /// Runs one tool for `principal` through cua-driver's own MCP handler.
    async fn dispatch(
        &self,
        principal: Option<Principal>,
        name: &str,
        arguments: Value,
        timeout: Option<&cua_proto::wkt::Duration>,
    ) -> Result<CallToolResponse, Status> {
        let tools = self.tools()?.clone();
        let list = tools.admission_inventory();
        let known = list
            .get("tools")
            .and_then(Value::as_array)
            .is_some_and(|tools| tools.iter().any(|t| t["name"] == name));
        if !known {
            return Err(status(
                Code::NotFound,
                ErrorReason::Unspecified,
                format!("unknown tool {name:?}"),
            ));
        }
        if !arguments.is_object() {
            return Err(crate::error::invalid(
                "arguments_json must be a JSON object",
            ));
        }
        let rpc: RpcRequest = serde_json::from_value(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments },
        }))
        .map_err(|e| crate::error::internal(e.to_string()))?;
        let session = format!(
            "grpc-{}",
            principal
                .map(|p| p.id)
                .filter(|id| !id.is_empty())
                .unwrap_or_else(|| "anonymous".into())
        );
        let call = handle_request_with_transport_session(rpc, json!(1), tools.as_ref(), &session);
        let response = match crate::util::duration(timeout).filter(|d| !d.is_zero()) {
            Some(limit) => tokio::time::timeout(limit, call).await.map_err(|_| {
                status(
                    Code::DeadlineExceeded,
                    ErrorReason::Unspecified,
                    format!("tool {name:?} did not finish within {limit:?}"),
                )
            })?,
            None => tokio::time::timeout(Duration::from_secs(24 * 3600), call)
                .await
                .map_err(|_| crate::error::internal("tool call timed out"))?,
        };
        let value =
            serde_json::to_value(&response).map_err(|e| crate::error::internal(e.to_string()))?;
        if let Some(error) = value.get("error").filter(|e| !e.is_null()) {
            let code = error["code"].as_i64().unwrap_or(0);
            let message = error["message"]
                .as_str()
                .unwrap_or("tool call failed")
                .to_owned();
            let code = if code == -32602 {
                Code::InvalidArgument
            } else {
                Code::Internal
            };
            return Err(status(code, ErrorReason::Unspecified, message));
        }
        Ok(call_response(&value["result"]))
    }

    /// Opens a `CallSealedTool` envelope with this guest's own key.
    /// The errors never quote the opened call.
    fn open_sealed_call(&self, wire: &[u8]) -> Result<SealedCall, Status> {
        let refused = |e| crate::error::invalid(format!("sealed call: {e}"));
        let envelope = cua_machine_seal::SealedEnvelope::from_bytes(wire).map_err(refused)?;
        let keypair = self.ctx.machine_seal().ok_or_else(|| {
            crate::error::unsupported(
                cua_machine_seal::SEALED_CALL_FEATURE,
                "this guest has no sealed-delivery key",
            )
        })?;
        // Only the sender knows the Space's instance id. It is authenticated
        // with the call, so an envelope relabelled on the way does not open.
        let plaintext = cua_machine_seal::open(
            &keypair,
            envelope.space_id(),
            cua_machine_seal::purpose::KEYVAULT_SITE_LOGIN,
            &self.ctx.seal_replay_guard(),
            &envelope,
        )
        .map_err(refused)?;
        serde_json::from_slice(&plaintext)
            .map_err(|_| crate::error::invalid("sealed call: not a tool call"))
    }
}

fn schema_text(value: Option<&Value>) -> String {
    value.map(|v| v.to_string()).unwrap_or_default()
}

/// Converts the registry's `tools/list` JSON into `ToolInfo`s.
pub fn tool_infos(list: &Value) -> Vec<ToolInfo> {
    list.get("tools")
        .and_then(Value::as_array)
        .map(|tools| {
            tools
                .iter()
                .map(|tool| {
                    let annotations = tool.get("annotations");
                    let flag = |key: &str| {
                        annotations
                            .and_then(|a| a.get(key))
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                    };
                    ToolInfo {
                        name: tool["name"].as_str().unwrap_or_default().to_owned(),
                        description: tool["description"].as_str().unwrap_or_default().to_owned(),
                        input_schema_json: schema_text(tool.get("inputSchema")),
                        output_schema_json: schema_text(tool.get("outputSchema")),
                        read_only: flag("readOnlyHint"),
                        destructive: flag("destructiveHint"),
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Converts an MCP tool result into a `CallToolResponse`.
pub fn call_response(result: &Value) -> CallToolResponse {
    let content = result
        .get("content")
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter_map(|part| match part.get("type").and_then(Value::as_str) {
                    Some("text") => Some(Content::Text(
                        part["text"].as_str().unwrap_or_default().to_owned(),
                    )),
                    Some("image") => {
                        let data = base64::engine::general_purpose::STANDARD
                            .decode(part["data"].as_str().unwrap_or_default())
                            .unwrap_or_default();
                        Some(Content::Image(ToolImage {
                            data,
                            mime_type: part["mimeType"].as_str().unwrap_or("image/png").to_owned(),
                        }))
                    }
                    Some(_) => Some(Content::Json(part.to_string())),
                    None => None,
                })
                .map(|c| ToolContent { content: Some(c) })
                .collect()
        })
        .unwrap_or_default();
    CallToolResponse {
        content,
        structured_json: result
            .get("structuredContent")
            .filter(|v| !v.is_null())
            .map(Value::to_string)
            .unwrap_or_default(),
        is_error: result
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    }
}

#[tonic::async_trait]
impl DriverService for DriverServiceImpl {
    async fn list_tools(
        &self,
        _request: Request<ListToolsRequest>,
    ) -> Result<Response<ListToolsResponse>, Status> {
        let list = self.tools()?.tools_list().await;
        Ok(Response::new(ListToolsResponse {
            tools: tool_infos(&list),
            contract_version: list
                .get("capability_version")
                .map(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| v.to_string())
                })
                .unwrap_or_default(),
        }))
    }

    async fn call_tool(
        &self,
        request: Request<CallToolRequest>,
    ) -> Result<Response<CallToolResponse>, Status> {
        let principal = caller(&request).principal;
        let body = request.into_inner();
        let arguments: Value = if body.arguments_json.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&body.arguments_json)
                .map_err(|e| crate::error::invalid(format!("arguments_json: {e}")))?
        };
        self.dispatch(principal, &body.name, arguments, body.timeout.as_ref())
            .await
            .map(Response::new)
    }

    async fn call_sealed_tool(
        &self,
        request: Request<CallSealedToolRequest>,
    ) -> Result<Response<CallSealedToolResponse>, Status> {
        let principal = caller(&request).principal;
        let body = request.into_inner();
        let SealedCall { name, arguments } = self.open_sealed_call(&body.sealed_call)?;
        // The answer goes back in the clear: no text from the tool or the
        // dispatcher, which could quote an argument.
        let response = self
            .dispatch(principal, &name, arguments, body.timeout.as_ref())
            .await
            .map_err(|e| {
                status(
                    e.code(),
                    ErrorReason::Unspecified,
                    "the sealed tool call could not be dispatched",
                )
            })?;
        Ok(Response::new(CallSealedToolResponse {
            structured_json: if response.is_error {
                String::new()
            } else {
                response.structured_json
            },
            is_error: response.is_error,
        }))
    }
}
