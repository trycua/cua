// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One daemon `call`: session identity, admission, policy and observation.

use cua_driver_core::daemon::{DaemonRequest, DaemonResponse, ToolObservationOrigin};
use cua_driver_core::protocol::{Response, ResponseBody};
use cua_driver_core::server::{
    observe_tool_completed, AgentCall, StdioExecutionPath, ToolObservationTimer,
};
use cua_driver_core::session::SessionTransport;
use serde_json::{json, Value};

use crate::sdk_adapter::SdkAdapter;

/// What telemetry records about a `call` whose client declared its origin.
struct Observation {
    timer: ToolObservationTimer,
    transport: SessionTransport,
}

impl Observation {
    fn finish(self, result: Value) -> Value {
        let response = Response::ok(Value::Null, result);
        let outcome = self.timer.finish(&response);
        observe_tool_completed(outcome, self.transport);
        match response.body {
            ResponseBody::Result { result } => result,
            ResponseBody::Error { .. } => unreachable!("constructed ok response"),
        }
    }

    fn fail(self, exit_code: i32) {
        self.finish(json!({
            "content": [],
            "isError": true,
            "structuredContent": { "exit_code": exit_code },
        }));
    }
}

/// Run one `call` request the way every daemon client gets it.
pub async fn invoke_daemon_tool(sdk: &SdkAdapter, request: DaemonRequest) -> DaemonResponse {
    if let Some(refusal) = sdk.permissions_pending_result() {
        return permissions_pending_response(request.observation_origin, refusal);
    }
    let observed_as = request.observation_origin.map(|origin| match origin {
        ToolObservationOrigin::McpProxy => SessionTransport::McpStdio,
        ToolObservationOrigin::Direct => SessionTransport::Daemon,
    });
    let tool_name = request.name.unwrap_or_default();
    let known_tool = sdk.is_known_tool(&tool_name);
    let mut args = request.args.unwrap_or_else(|| json!({}));
    cua_driver_core::tool_args::sanitize_reserved_args(&mut args);
    let transport_session = request.session_id.as_deref();
    let effective_session = args["session"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or(transport_session)
        .map(str::to_owned);
    let observation = observed_as.map(|transport| Observation {
        timer: ToolObservationTimer::start_with_operation(
            tool_name.clone(),
            cua_driver_core::server::tool_operation(&tool_name, Some(&args)),
            known_tool,
            true,
            StdioExecutionPath::DirectDaemon,
        ),
        transport,
    });
    let finish = |observation: Option<Observation>, result: Value| {
        DaemonResponse::ok(match observation {
            Some(observation) => observation.finish(result),
            None => result,
        })
    };
    let fail = |observation: Option<Observation>, error: String, exit_code: i32| {
        if let Some(observation) = observation {
            observation.fail(exit_code);
        }
        DaemonResponse::err(error, exit_code)
    };

    let ended = effective_session
        .as_deref()
        .is_some_and(|sid| sdk.is_session_ended(sid, transport_session));
    if let Some(sid) = &effective_session {
        // Only the core lookup knows whether this caller owns a visible session.
        if ended && tool_name != "get_session" && !is_session_lifecycle_tool(&tool_name) {
            // An unnamed call's lifecycle id is the transport session, which
            // is not a label the caller can pass back to start_session.
            let public_label = (transport_session != Some(sid)).then_some(sid.as_str());
            // The same tool result the in-process runtime returns, so every
            // socket client can branch on the `session_ended` code.
            let refusal =
                serde_json::to_value(cua_driver_core::wire::session_ended_refusal(public_label))
                    .expect("tool result is serializable");
            return finish(observation, refusal);
        }
    }
    if !known_tool {
        return fail(observation, format!("Unknown tool: {tool_name}"), 64);
    }
    cua_driver_core::restrictions::refresh_user_policy().await;
    if let Err(error) = cua_driver_core::restrictions::authorize_tool_call(&tool_name, &args) {
        return fail(observation, error.to_string(), 1);
    }
    // Only `start_session` brings an ended session back.
    let agent_call = observed_as
        .zip(effective_session.filter(|_| !ended || tool_name == "start_session"))
        .and_then(|(transport, sid)| AgentCall::begin(&sid, &tool_name, &args, transport));
    match sdk
        .invoke_transport(&tool_name, args, transport_session)
        .await
    {
        Ok(result) => {
            if let Some(call) = agent_call {
                call.complete();
            }
            finish(observation, result)
        }
        Err(error) => fail(observation, error, 1),
    }
}

/// Whether `tool_name` manages session lifecycle and so must be EXEMPT from the
/// resurrection guard. `start_session` revives an ended id (the explicit,
/// caller-intended way to reuse one) and `end_session` is idempotent — both
/// would be wrongly rejected if the guard gated them on an already-ended id.
pub(crate) fn is_session_lifecycle_tool(tool_name: &str) -> bool {
    matches!(tool_name, "start_session" | "end_session")
}

/// A pending gate answers before every other socket refusal (unknown tool,
/// ended session, authorization). Direct socket clients read it as a
/// retryable transport error (`EX_TEMPFAIL`). The MCP proxy forwards tool
/// results, so it gets the structured `permissions_pending` refusal instead.
fn permissions_pending_response(
    request_origin: Option<ToolObservationOrigin>,
    refusal: Value,
) -> DaemonResponse {
    if request_origin == Some(ToolObservationOrigin::McpProxy) {
        return DaemonResponse::ok(refusal);
    }
    let message = refusal
        .pointer("/structuredContent/refusal/message")
        .and_then(Value::as_str)
        .unwrap_or("permissions_pending")
        .to_owned();
    DaemonResponse::err(message, 75)
}
