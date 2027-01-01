// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Keep each parity probe on one connection. Native captures, element
//! references and configuration belong to that session.
use cua_driver_core::{
    daemon::DaemonRequest,
    ipc::{ConnectPolicy, LocalIpcClient},
};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

pub struct Client {
    pipe: LocalIpcClient,
    timeout: Duration,
}

impl Client {
    pub fn connect(seconds: u64) -> Self {
        Self {
            pipe: LocalIpcClient::connect(r"\\.\pipe\cua-driver", ConnectPolicy::ONCE)
                .expect("open the running driver daemon's pipe"),
            timeout: Duration::from_secs(seconds),
        }
    }

    pub fn call(&mut self, tool: &str, args: Value) -> Value {
        let request = DaemonRequest {
            name: Some(tool.into()),
            args: Some(args),
            ..DaemonRequest::new("call")
        };
        self.exchange(&request)
    }

    pub fn exchange(&mut self, request: &impl serde::Serialize) -> Value {
        let line = self
            .pipe
            .exchange_line(
                &serde_json::to_vec(request).unwrap(),
                Instant::now() + self.timeout,
            )
            .expect("daemon exchange");
        serde_json::from_str(&line).expect("daemon response")
    }

    pub fn native_capture(&mut self, pid: u64, window_id: u64) -> String {
        let state = self.call(
            "get_window_state",
            json!({
                "pid":pid,"window_id":window_id,"max_image_dimension":0
            }),
        );
        state["result"]["structuredContent"]["capture_id"]
            .as_str()
            .expect("native window screenshot")
            .to_owned()
    }

    pub fn windows(&mut self) -> Vec<Value> {
        let mut response = self.call("list_windows", json!({}));
        std::mem::take(
            response["result"]["structuredContent"]["windows"]
                .as_array_mut()
                .expect("list_windows returned no windows array"),
        )
    }

    pub fn window(&mut self, apps: &[&str]) -> (u64, u64) {
        let windows = self.windows();
        ids(find(&windows, apps).unwrap_or_else(|| panic!("missing window for {apps:?}")))
    }
}

pub fn find<'a>(windows: &'a [Value], apps: &[&str]) -> Option<&'a Value> {
    windows.iter().find(|window| {
        let app = window["app_name"].as_str().unwrap_or("").to_lowercase();
        apps.iter().any(|name| app.contains(name))
    })
}

pub fn ids(window: &Value) -> (u64, u64) {
    (
        window["pid"].as_u64().expect("pid"),
        window["window_id"].as_u64().expect("window_id"),
    )
}

pub fn text(reply: &Value) -> &str {
    reply["result"]["content"][0]["text"]
        .as_str()
        .or_else(|| reply["error"].as_str())
        .unwrap_or_else(|| panic!("missing text in {reply}"))
}
