// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use std::sync::Mutex;

use async_trait::async_trait;
use cua_driver_core::{
    protocol::Request,
    server::{handle_request_with_transport_session, ToolProvider},
};
use serde_json::{json, Value};

#[derive(Default)]
struct CaptureProvider {
    calls: Mutex<Vec<(Option<String>, Value)>>,
}

#[async_trait]
impl ToolProvider for CaptureProvider {
    fn is_known_tool(&self, _name: &str) -> bool {
        true
    }

    async fn tools_list(&self) -> Value {
        self.admission_inventory().into_owned()
    }

    fn admission_inventory(&self) -> std::borrow::Cow<'_, Value> {
        std::borrow::Cow::Owned(json!({"tools": []}))
    }

    async fn invoke_tool(&self, name: &str, arguments: Value) -> Result<Value, String> {
        self.invoke_with_transport(name, arguments, None).await
    }
    async fn invoke_with_transport(
        &self,
        _name: &str,
        arguments: Value,
        owner: Option<&str>,
    ) -> Result<Value, String> {
        self.calls
            .lock()
            .unwrap()
            .push((owner.map(str::to_owned), arguments));
        Ok(json!({
            "content": [{"type": "text", "text": "ok"}],
            "isError": false
        }))
    }
}

fn tool_call(id: u64, name: &str, arguments: Value) -> Request {
    serde_json::from_value(json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {"name": name, "arguments": arguments}
    }))
    .unwrap()
}

async fn dispatch(provider: &CaptureProvider, id: u64, name: &str, arguments: Value) {
    let request = tool_call(id, name, arguments);
    let _ =
        handle_request_with_transport_session(request, json!(id), provider, "transport-1").await;
}

#[tokio::test]
async fn named_and_implicit_recording_calls_share_the_transport_resolved_identity() {
    let provider = CaptureProvider::default();

    dispatch(
        &provider,
        1,
        "start_recording",
        json!({"output_dir": "/tmp/named", "session": "demo"}),
    )
    .await;
    dispatch(
        &provider,
        2,
        "click",
        json!({"x": 1, "y": 2, "session": "demo"}),
    )
    .await;
    dispatch(
        &provider,
        3,
        "start_recording",
        json!({"output_dir": "/tmp/implicit"}),
    )
    .await;
    dispatch(&provider, 4, "click", json!({"x": 3, "y": 4})).await;

    let calls = provider.calls.lock().unwrap();
    assert_eq!(calls.len(), 4);

    for (index, (owner, args)) in calls.iter().enumerate() {
        assert_eq!(owner.as_deref(), Some("transport-1"));
        assert_eq!(args["session"].as_str(), (index < 2).then_some("demo"));
        assert!(args.get("_session_id").is_none() && args.get("_transport_session_id").is_none());
    }
}
