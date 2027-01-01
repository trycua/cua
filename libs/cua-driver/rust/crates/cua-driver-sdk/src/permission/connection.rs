// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Only clients that install a policy opt into a persistent connection.
//! A broken or cancelled exchange closes it. Retrying on a fresh socket
//! would silently lose the policy and could repeat an action.
use super::{AskReply, AskRequest, PermissionUI};
use crate::{check_daemon_metadata, DaemonBackend, DaemonMetadata, DaemonRequest, DriverError};
use cua_driver_core::{
    daemon::{DaemonResponse, REPLY_DEADLINE},
    ipc::{lanes, ConnectPolicy, LocalIpcStream},
};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use tokio::{
    io::{AsyncWriteExt, BufReader},
    sync::{watch, Mutex, RwLock},
};

#[derive(Default)]
enum State {
    #[default]
    Legacy,
    Connected(Arc<Connection>),
    Closed,
}

#[derive(Default)]
pub(crate) struct Transport {
    state: RwLock<State>,
    used_legacy_session: AtomicBool,
    pub(crate) ui: Option<Arc<dyn PermissionUI>>,
}

impl Transport {
    pub(crate) fn legacy(&mut self) -> bool {
        matches!(self.state.get_mut(), State::Legacy)
    }

    pub(crate) async fn close(&self) {
        let mut state = self.state.write().await;
        if let State::Connected(connection) = &*state {
            connection.closed.send_replace(true);
            connection.stream.lock().await.take();
            *state = State::Closed;
        }
    }
}

struct Connection {
    path: String,
    stream: Mutex<Option<BufReader<LocalIpcStream>>>,
    tools: Mutex<()>,
    revision: watch::Sender<()>,
    closed: watch::Sender<bool>,
}

fn protocol(error: impl std::fmt::Display) -> DriverError {
    DriverError::Protocol {
        reason: error.to_string(),
    }
}

fn transport(path: &str, error: impl std::fmt::Display) -> DriverError {
    DriverError::Transport {
        socket_path: path.into(),
        reason: error.to_string(),
    }
}

fn result(reply: DaemonResponse) -> Result<Value, DriverError> {
    if !reply.ok {
        return Err(protocol(
            reply.error.unwrap_or_else(|| "request rejected".into()),
        ));
    }
    reply
        .result
        .ok_or_else(|| protocol("missing daemon result"))
}

impl Connection {
    async fn connect(path: &str) -> Result<Self, DriverError> {
        let stream = LocalIpcStream::connect(path, ConnectPolicy::REQUEST)
            .await
            .map_err(|e| transport(path, e))?;
        let client = Self {
            path: path.into(),
            stream: Mutex::new(Some(BufReader::new(stream))),
            tools: Mutex::new(()),
            revision: watch::channel(()).0,
            closed: watch::channel(false).0,
        };
        client.metadata().await?;
        Ok(client)
    }

    async fn metadata(&self) -> Result<DaemonMetadata, DriverError> {
        let reply = self.exchange(DaemonRequest::metadata()).await?;
        check_daemon_metadata(&self.path, reply.into_metadata())
    }

    async fn exchange(&self, request: DaemonRequest) -> Result<DaemonResponse, DriverError> {
        let mut closed = self.closed.subscribe();
        let mut slot = self.stream.lock().await;
        if *closed.borrow() {
            return Err(DriverError::Shutdown);
        }
        let mut stream = slot
            .take()
            .ok_or_else(|| transport(&self.path, "policy socket closed"))?;
        let exchange = async {
            let line = lanes::line(&request, lanes::MAX_REPLY).map_err(protocol)?;
            stream
                .get_mut()
                .write_all(&line)
                .await
                .map_err(|e| transport(&self.path, e))?;
            let line = lanes::Lines::new(&mut stream, lanes::MAX_REPLY)
                .next()
                .await
                .map_err(|e| transport(&self.path, e))?
                .ok_or_else(|| transport(&self.path, "policy socket closed"))?;
            serde_json::from_slice(&line).map_err(protocol)
        };
        let reply = tokio::select! {
            biased;
            _ = closed.changed() => return Err(DriverError::Shutdown),
            reply = tokio::time::timeout(REPLY_DEADLINE, exchange) =>
                reply.map_err(|e| transport(&self.path, e))??,
        };
        *slot = Some(stream);
        Ok(reply)
    }

    async fn request(
        &self,
        mut request: DaemonRequest,
        ui: Option<&dyn PermissionUI>,
    ) -> Result<DaemonResponse, DriverError> {
        request.session_id = None;
        if request.method != "call" {
            return self.exchange(request).await;
        }
        let _turn = self.tools.lock().await;
        let mut revision = self.revision.subscribe();
        let mut closed = self.closed.subscribe();
        let mut response = self.exchange(request).await?;
        while response.ok {
            let Some(prompt) = response
                .result
                .as_ref()
                .filter(|v| v.get("permission_prompt").is_some())
            else {
                break;
            };
            let id = prompt["request_id"]
                .as_str()
                .ok_or_else(|| protocol("missing prompt id"))?;
            let request = serde_json::from_value::<AskRequest>(prompt["permission_prompt"].clone())
                .map_err(protocol)?;
            // Release the socket while the host is deciding. A concurrent
            // set_policy, status or shutdown must not wait for a person.
            let reply = match ui {
                Some(ui) => tokio::select! {
                    biased;
                    _ = closed.changed() => return Err(DriverError::Shutdown),
                    _ = revision.changed() => return Err(protocol("permission prompt revoked")),
                    answer = ui.show_prompt(request) => answer,
                },
                None => AskReply::Deny,
            };
            response = self
                .exchange(DaemonRequest::direct(
                    "answer_prompt",
                    Some(json!({
                        "request_id": id, "reply": reply
                    })),
                ))
                .await?;
        }
        Ok(response)
    }
}

impl DaemonBackend {
    pub(crate) async fn compatible_metadata(&self) -> Result<DaemonMetadata, DriverError> {
        match &*self.policy.state.read().await {
            State::Legacy => self.endpoint_metadata().await,
            State::Connected(connection) => connection.metadata().await,
            State::Closed => Err(DriverError::Shutdown),
        }
    }

    pub(crate) async fn install(&self, policy: Value) -> Result<(), DriverError> {
        let mut state = self.policy.state.write().await;
        if matches!(*state, State::Legacy) {
            // From this point on, even a failed handshake cannot put the
            // client back on the one-shot, unrestricted transport.
            *state = State::Closed;
            let client = Connection::connect(&self.socket_path).await?;
            if self.policy.used_legacy_session.load(Ordering::Acquire) {
                result(client.exchange(self.end_request()).await?)?;
            }
            *state = State::Connected(Arc::new(client));
        }
        let State::Connected(client) = &*state else {
            return Err(DriverError::Shutdown);
        };
        let reply = client
            .exchange(DaemonRequest::set_policy(policy, self.policy.ui.is_some()))
            .await?;
        client.revision.send_replace(());
        if !reply.ok {
            // An older daemon may reject the new method without ever
            // binding the socket. Never send a tool down that connection.
            *state = State::Closed;
            return Err(DriverError::Configuration {
                reason: reply.error.unwrap_or_else(|| "set_policy rejected".into()),
            });
        }
        if !reply
            .result
            .is_some_and(|value| value["set_policy"] == true)
        {
            *state = State::Closed;
            return Err(protocol("missing set_policy acknowledgement"));
        }
        Ok(())
    }

    pub(crate) async fn status(&self) -> Result<super::DaemonStatus, DriverError> {
        let reply = match &*self.policy.state.read().await {
            State::Legacy => {
                Connection::connect(&self.socket_path)
                    .await?
                    .exchange(DaemonRequest::status())
                    .await?
            }
            State::Connected(client) => client.exchange(DaemonRequest::status()).await?,
            State::Closed => return Err(DriverError::Shutdown),
        };
        serde_json::from_value(result(reply)?).map_err(protocol)
    }

    pub(crate) async fn request(
        &self,
        request: DaemonRequest,
    ) -> Result<DaemonResponse, DriverError> {
        let state = self.policy.state.read().await;
        match &*state {
            State::Connected(connection) => {
                let connection = connection.clone();
                drop(state);
                connection.request(request, self.policy.ui.as_deref()).await
            }
            State::Closed => Err(DriverError::Shutdown),
            State::Legacy => {
                self.endpoint_metadata().await?;
                if request.method == "call" {
                    self.policy
                        .used_legacy_session
                        .store(true, Ordering::Release);
                }
                let path = self.socket_path.clone();
                tokio::task::spawn_blocking(move || crate::send_request(&path, &request))
                    .await
                    .map_err(protocol)?
                    .map_err(|e| transport(&self.socket_path, e))
            }
        }
    }
}
