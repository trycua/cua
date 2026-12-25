// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Transport-facing adapter over the public Cua Driver SDK contract.
//!
//! The daemon, MCP transports, and finite CLI inspection commands all consume
//! this adapter. Platform registries remain private to `cua-driver-sdk`.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
};

use cua_driver_core::server::ToolProvider;
use cua_driver_sdk::{CuaDriver, CuaDriverSession, TrustedSessionOptions};
use serde_json::{json, Value};

#[derive(Default)]
struct PublicSessionState {
    known: HashSet<String>,
    ended: HashMap<String, u64>,
    next_tombstone: u64,
}

impl PublicSessionState {
    fn mark_ended(&mut self, session: &str) -> u64 {
        self.next_tombstone = self.next_tombstone.wrapping_add(1).max(1);
        let marker = self.next_tombstone;
        self.ended.insert(session.to_owned(), marker);
        marker
    }

    fn rollback_ended(&mut self, session: &str, marker: u64, previous: Option<u64>) {
        if self.ended.get(session).copied() != Some(marker) {
            return;
        }
        match previous {
            Some(previous) => {
                self.ended.insert(session.to_owned(), previous);
            }
            None => {
                self.ended.remove(session);
            }
        }
    }
}

pub struct SdkAdapter {
    driver: Arc<CuaDriver>,
    tools_list: Value,
    // Runtime-adapter-local mirror used only for the legacy socket's early
    // resurrection refusal. Core owns the authoritative runtime-private
    // tombstone; keeping this mirror on the adapter preserves the early
    // `session_ended` refusal without reintroducing process-global public
    // session IDs.
    public_sessions: Arc<Mutex<PublicSessionState>>,
    runtime_prefix: String,
    runtime_scope: String,
    _session_end_hook: cua_driver_core::session::HookRegistration,
    _session_revive_hook: cua_driver_core::session::HookRegistration,
    session_lifecycle: tokio::sync::Mutex<()>,
}

impl SdkAdapter {
    pub fn create_envelope_receiver(
        &self,
        mode: cua_driver_sdk::SessionPermissionMode,
    ) -> Result<
        (
            Arc<cua_driver_sdk::remote_receiver::DriverEnvelopeReceiver>,
            String,
        ),
        String,
    > {
        // Only the trusted launcher selects this mode. The runtime's immutable
        // ceiling still rejects incompatible sessions.
        let public_session = format!("http-{}", uuid::Uuid::new_v4());
        let options = TrustedSessionOptions {
            public_session: public_session.clone(),
            mode,
            ttl_seconds: 3600,
            idle_ttl_seconds: 300,
            capability_manifest_path: None,
        };
        cua_driver_sdk::remote_receiver::DriverEnvelopeReceiver::for_driver(
            self.driver.clone(),
            options,
        )
        .map(|receiver| (receiver, public_session))
        .map_err(|error| error.to_string())
    }

    pub async fn load(driver: Arc<CuaDriver>) -> anyhow::Result<Arc<Self>> {
        let tools_list = fetch_tools_list(&driver).await?;
        let runtime_prefix = driver.runtime_scope_prefix().ok_or_else(|| {
            anyhow::anyhow!("SDK adapter requires a directly owned embedded runtime")
        })?;
        let runtime_scope = runtime_prefix
            .strip_prefix("__cua_runtime_")
            .and_then(|value| value.strip_suffix(':'))
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow::anyhow!("SDK adapter received an invalid runtime scope"))?
            .to_owned();
        let public_sessions = Arc::new(Mutex::new(PublicSessionState::default()));
        let hook_sessions = public_sessions.clone();
        let hook_prefix = runtime_prefix.clone();
        let session_end_hook =
            cua_driver_core::session::register_scoped_session_end_hook(move |session| {
                let Some(public) = session.strip_prefix(&hook_prefix) else {
                    return;
                };
                if public.is_empty() || public == "default" {
                    return;
                }
                let mut sessions = hook_sessions.lock().unwrap();
                sessions.known.insert(public.to_owned());
                sessions.mark_ended(public);
            });
        // Core also revives an idle-reclaimed session on its owner's next
        // call, not only through start_session, so follow every revival.
        let revive_sessions = public_sessions.clone();
        let revive_prefix = runtime_prefix.clone();
        let session_revive_hook =
            cua_driver_core::session::register_scoped_session_revive_hook(move |session| {
                if let Some(public) = session.strip_prefix(&revive_prefix) {
                    revive_sessions.lock().unwrap().ended.remove(public);
                }
            });
        Ok(Arc::new(Self {
            driver,
            tools_list,
            public_sessions,
            runtime_prefix,
            runtime_scope,
            _session_end_hook: session_end_hook,
            _session_revive_hook: session_revive_hook,
            session_lifecycle: tokio::sync::Mutex::new(()),
        }))
    }

    pub fn driver(&self) -> Arc<CuaDriver> {
        self.driver.clone()
    }

    /// Borrow the policy-filtered inventory for schema lookup. Only an
    /// explicit list/describe needs a fresh timeout in the returned schema.
    pub fn inventory(&self) -> &Value {
        &self.tools_list
    }

    pub async fn tools_list(&self) -> Value {
        let mut list = match fetch_tools_list(&self.driver).await {
            Ok(list) => list,
            Err(error) => {
                tracing::warn!(
                    %error,
                    "live SDK tool listing failed; falling back to cached startup inventory"
                );
                self.tools_list.clone()
            }
        };
        if let Some(tools) = list.get_mut("tools").and_then(Value::as_array_mut) {
            if let Some(tool) = tools
                .iter_mut()
                .find(|tool| tool["name"] == "get_window_state")
            {
                cua_driver_core::tool_schema::refresh_window_timeout(&mut tool["inputSchema"]);
            }
        }
        list
    }

    pub fn permissions_pending_result(&self) -> Option<Value> {
        self.driver.permissions_pending_result()
    }

    pub fn is_known_tool(&self, name: &str) -> bool {
        self.driver.local_is_known_tool(name).unwrap_or(false)
    }

    pub fn describe(&self, name: &str) -> Option<Value> {
        self.inventory()
            .get("tools")?
            .as_array()?
            .iter()
            .find(|tool| tool.get("name").and_then(Value::as_str) == Some(name))
            .map(|tool| {
                let mut schema = tool.get("inputSchema").cloned().unwrap_or_else(|| json!({"type": "object"}));
                if name == "get_window_state" {
                    cua_driver_core::tool_schema::refresh_window_timeout(&mut schema);
                }
                json!({
                    "name": tool.get("name").cloned().unwrap_or(Value::Null),
                    "description": tool.get("description").cloned().unwrap_or(Value::String(String::new())),
                    "input_schema": schema,
                })
            })
    }

    /// Legacy daemon inventory shape consumed by released socket clients.
    pub async fn daemon_tools_list(&self) -> Value {
        daemon_tools_list_from(&self.tools_list().await)
    }

    pub async fn invoke_raw(&self, name: &str, arguments: Value) -> Result<Value, String> {
        let _lifecycle = if matches!(name, "start_session" | "end_session") {
            Some(self.session_lifecycle.lock().await)
        } else {
            None
        };
        let public_session = arguments
            .get("session")
            .and_then(Value::as_str)
            .filter(|session| !session.is_empty() && *session != "default")
            .map(str::to_owned);
        // The socket adapter's compatibility tombstone is keyed by the value
        // its early guard sees. Explicit sessions use their public label;
        // unnamed sessions use the transport-minted lifecycle id. Tracking
        // both shapes lets an explicit start_session revive either episode.
        let mirror_session = public_session.clone().or_else(|| {
            arguments
                .get("_session_id")
                .and_then(Value::as_str)
                .filter(|session| !session.is_empty() && *session != "default")
                .map(str::to_owned)
        });
        let ending_session = (name == "end_session")
            .then_some(mirror_session.as_deref())
            .flatten();
        if let Some(session) = &mirror_session {
            self.public_sessions
                .lock()
                .unwrap()
                .known
                .insert(session.clone());
        }
        let ending_tombstone = ending_session.map(|session| {
            // Mark before dispatch so a concurrently arriving legacy socket
            // call cannot slip through after teardown has begun.
            let mut sessions = self.public_sessions.lock().unwrap();
            let previous = sessions.ended.get(session).copied();
            let marker = sessions.mark_ended(session);
            (session, marker, previous)
        });

        let result = self
            .driver
            .call_tool_from_trusted_adapter(name, arguments)
            .await
            .map_err(|error| {
                if let Some((session, marker, previous)) = ending_tombstone {
                    self.public_sessions
                        .lock()
                        .unwrap()
                        .rollback_ended(session, marker, previous);
                }
                error.to_string()
            })?;
        let value: Value = serde_json::from_str(&result.raw_json).map_err(|error| {
            if let Some((session, marker, previous)) = ending_tombstone {
                self.public_sessions
                    .lock()
                    .unwrap()
                    .rollback_ended(session, marker, previous);
            }
            format!("{name} returned invalid SDK result JSON: {error}")
        })?;
        let failed = value.get("isError").and_then(Value::as_bool) == Some(true);
        if failed {
            if let Some((session, marker, previous)) = ending_tombstone {
                self.public_sessions
                    .lock()
                    .unwrap()
                    .rollback_ended(session, marker, previous);
            }
        } else if name == "start_session" {
            if let Some(session) = mirror_session.as_deref() {
                self.public_sessions.lock().unwrap().ended.remove(session);
            }
        }
        Ok(value)
    }

    /// Whether the legacy socket must refuse a call on this ended session
    /// from `transport_session`. Core recreates the session on the call, so
    /// it is not refused, when it is a session of that transport reclaimed
    /// by the idle sweep, or a label whose owner transport has
    /// closed since and that was not ended with `end_session`.
    pub fn is_session_ended(&self, session: &str, transport_session: Option<&str>) -> bool {
        if !self
            .public_sessions
            .lock()
            .unwrap()
            .ended
            .contains_key(session)
        {
            return false;
        }
        let internal = format!("{}{session}", self.runtime_prefix);
        let owner = format!(
            "{}{}",
            self.runtime_prefix,
            transport_session.unwrap_or(session)
        );
        !cua_driver_core::session::recreates_on_next_call(&internal, &owner)
    }

    pub fn mark_all_sessions_ended(&self) {
        let mut sessions = self.public_sessions.lock().unwrap();
        let known = sessions.known.iter().cloned().collect::<Vec<_>>();
        for session in known {
            sessions.mark_ended(&session);
        }
    }

    pub async fn revoke_all_sessions(&self) -> usize {
        let _lifecycle = self.session_lifecycle.lock().await;
        cua_driver_core::session::suspend_runtime_scope(&self.runtime_scope);
        let count = cua_driver_core::session::revoke_sessions_with_prefix(&self.runtime_prefix);
        self.mark_all_sessions_ended();
        // Revoking everything must not leave an already-approved browser
        // socket parked for a later session.
        cua_driver_core::browser::engine::close_parked_browser_sockets().await;
        count
    }

    pub fn begin_tool_call(
        &self,
        name: &str,
        arguments: &Value,
        transport: cua_driver_core::session::SessionTransport,
        client_kind: cua_driver_core::session::SessionClientKind,
    ) -> Option<cua_driver_core::session::SessionToolContext> {
        let observed_state = arguments
            .get("session")
            .and_then(Value::as_str)
            .filter(|session| !session.is_empty() && *session != "default")
            .map(|session| self.public_session_observation_state(session));
        cua_driver_core::session::begin_tool_call_with_state(
            name,
            arguments,
            self.is_known_tool(name),
            transport,
            client_kind,
            observed_state,
        )
    }

    fn public_session_observation_state(
        &self,
        session: &str,
    ) -> cua_driver_core::session::SessionObservationState {
        let sessions = self.public_sessions.lock().unwrap();
        cua_driver_core::session::SessionObservationState {
            ended: sessions.ended.contains_key(session),
        }
    }

    pub async fn end_session(&self, session: &str) -> Result<(), String> {
        let value = self
            .invoke_raw("end_session", json!({"session": session}))
            .await?;
        // `invoke_raw` returns `Ok` even when the tool result carries
        // `isError: true`, because a tool-level failure is not a transport
        // failure. `revoke_authorization` must not report a successful revoke
        // for a session the tool refused to end, so surface the error here.
        if value.get("isError").and_then(Value::as_bool) == Some(true) {
            let detail = value
                .get("content")
                .and_then(Value::as_array)
                .and_then(|items| {
                    items.iter().find_map(|item| {
                        item.get("text")
                            .and_then(Value::as_str)
                            .filter(|text| !text.is_empty())
                    })
                })
                .unwrap_or("the end_session tool reported an error");
            return Err(format!(
                "end_session did not end session '{session}': {detail}"
            ));
        }
        Ok(())
    }

    pub fn end_transport_sessions(&self, transport_session: &str) -> usize {
        let owner = format!("{}{}", self.runtime_prefix, transport_session);
        cua_driver_core::session::end_sessions_for_owner(
            &owner,
            cua_driver_core::session::SessionEndReason::ProcessExit,
        )
    }

    pub fn operator_sessions_json(&self) -> Value {
        let sessions = cua_driver_core::session::list_session_snapshots_with_prefix(
            &self.runtime_prefix,
            cua_driver_core::session::DEFAULT_SESSION_IDLE_TTL,
        )
        .into_iter()
        .map(|session| {
            let owner_short_id = session
                .owner_transport
                .chars()
                .filter(|ch| ch.is_ascii_alphanumeric())
                .rev()
                .take(8)
                .collect::<String>()
                .chars()
                .rev()
                .collect::<String>();
            json!({
                "session": session.public_label.as_deref().and_then(cursor_overlay::sanitize_session_label),
                "implicit": session.implicit,
                "state": if session.ending { "ending" } else { "active" },
                "client_kind": session.client_kind.as_str(),
                "transport": session.transport.as_str(),
                "owner_short_id": owner_short_id,
                "cursor_visible": cua_driver_core::session::cursor_visible(&session.runtime_id),
                "recording_active": cua_driver_core::session::recording_active(&session.runtime_id),
                "started_seconds_ago": session.started_for.as_secs(),
                "idle_seconds": session.idle.as_secs(),
                "expires_in_seconds": session.expires_in.as_secs(),
            })
        })
        .collect::<Vec<_>>();
        let count = sessions.len();
        json!({
            "sessions": sessions,
            "count": count,
        })
    }

    pub fn create_trusted_session_for_transport(
        &self,
        options: TrustedSessionOptions,
        transport_session: &str,
    ) -> Result<Arc<CuaDriverSession>, String> {
        self.driver
            .create_trusted_session_for_transport(options, transport_session)
            .map_err(|error| error.to_string())
    }

    pub async fn shutdown(&self) -> Result<(), String> {
        self.driver
            .shutdown()
            .await
            .map_err(|error| error.to_string())
    }
}

async fn fetch_tools_list(driver: &CuaDriver) -> anyhow::Result<Value> {
    let tools_json = driver
        .list_tools_json()
        .await
        .map_err(|error| anyhow::anyhow!("load SDK tool inventory: {error}"))?;
    let tools_list: Value = serde_json::from_str(&tools_json)
        .map_err(|error| anyhow::anyhow!("parse SDK tool inventory: {error}"))?;
    if !tools_list.get("tools").is_some_and(Value::is_array) {
        anyhow::bail!("SDK tool inventory omitted tools array");
    }
    Ok(tools_list)
}

fn daemon_tools_list_from(tools_list: &Value) -> Value {
    let tools = tools_list
            .get("tools")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|tool| {
                let annotations = tool.get("annotations").unwrap_or(&Value::Null);
                let mut daemon_tool = json!({
                    "name": tool.get("name").cloned().unwrap_or(Value::Null),
                    "description": tool.get("description").cloned().unwrap_or(Value::String(String::new())),
                    "input_schema": tool.get("inputSchema").cloned().unwrap_or_else(|| json!({"type": "object"})),
                    "read_only": annotations.get("readOnlyHint").cloned().unwrap_or(Value::Bool(false)),
                    "destructive": annotations.get("destructiveHint").cloned().unwrap_or(Value::Bool(false)),
                    "idempotent": annotations.get("idempotentHint").cloned().unwrap_or(Value::Bool(false)),
                    "open_world": annotations.get("openWorldHint").cloned().unwrap_or(Value::Bool(false)),
                    "capabilities": tool.get("capabilities").cloned().unwrap_or_else(|| json!([])),
                    "risk": tool.get("risk").cloned().unwrap_or(Value::Null),
                });
                if let Some(output_schema) = tool.get("outputSchema") {
                    daemon_tool
                        .as_object_mut()
                        .expect("daemon tool entry is an object")
                        .insert("output_schema".into(), output_schema.clone());
                }
                daemon_tool
            })
            .collect::<Vec<_>>();
    json!({
        "tools": tools,
        "capability_version": tools_list.get("capability_version").cloned().unwrap_or(Value::Null),
        "schema_version": tools_list.get("schema_version").cloned().unwrap_or(Value::Null),
        "enforcement_adapters": tools_list.get("enforcement_adapters").cloned().unwrap_or_else(|| json!([])),
        "tool_observation_owner": "daemon",
    })
}

#[async_trait::async_trait]
impl ToolProvider for SdkAdapter {
    fn admission_inventory(&self) -> std::borrow::Cow<'_, Value> {
        std::borrow::Cow::Borrowed(self.inventory())
    }

    async fn tools_list(&self) -> Value {
        SdkAdapter::tools_list(self).await
    }

    fn is_known_tool(&self, name: &str) -> bool {
        SdkAdapter::is_known_tool(self, name)
    }

    async fn invoke_tool(&self, name: &str, arguments: Value) -> Result<Value, String> {
        self.invoke_raw(name, arguments).await
    }
}

#[cfg(test)]
pub(crate) fn host_driver() -> Arc<cua_driver_sdk::CuaDriver> {
    cua_driver_sdk::CuaDriver::create_for_host(cua_driver_sdk::DriverHostOptions {
        cursor: cursor_overlay::CursorConfig {
            enabled: false,
            ..cursor_overlay::CursorConfig::default()
        },
        host_owns_permission_ux: false,
        host_bundle_id: None,
        prepare_desktop_environment: false,
        register_host_tools: None,
        authorization_host: None,
        activity_observer: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_shape_is_derived_from_canonical_mcp_inventory() {
        let tools_list = json!({
            "tools": [{
                "name": "probe",
                "description": "Probe.",
                "inputSchema": {"type": "object"},
                "annotations": {
                    "readOnlyHint": true,
                    "destructiveHint": false,
                    "idempotentHint": true,
                    "openWorldHint": false
                },
                "capabilities": ["probe.read"],
                "risk": {"level": "low"},
                "outputSchema": {
                    "type": "object",
                    "required": ["value"],
                    "properties": {"value": {"type": "string"}}
                }
            }],
            "capability_version": "1",
            "schema_version": "1",
            "enforcement_adapters": [{
                "id": "browser_prepare.existing_profile",
                "state": "active"
            }]
        });
        let daemon = daemon_tools_list_from(&tools_list);
        assert_eq!(daemon["tools"][0]["input_schema"]["type"], "object");
        assert_eq!(
            daemon["tools"][0]["output_schema"]["required"],
            json!(["value"])
        );
        assert_eq!(daemon["tools"][0]["read_only"], true);
        assert_eq!(
            daemon["enforcement_adapters"][0]["id"],
            "browser_prepare.existing_profile"
        );
        assert_eq!(daemon["tool_observation_owner"], "daemon");
    }

    #[tokio::test]
    async fn public_observation_mirror_tracks_end_and_revival() {
        let _runtime_guard = crate::test_runtime_lock().lock().await;
        let sdk = SdkAdapter::load(host_driver()).await.expect("SDK adapter");
        let session = "adapter-observation";

        let started = sdk
            .invoke_raw("start_session", json!({"session": session}))
            .await
            .expect("start session");
        assert_ne!(started["isError"], true);
        assert_eq!(
            sdk.public_session_observation_state(session),
            cua_driver_core::session::SessionObservationState { ended: false }
        );

        sdk.end_session(session).await.expect("end session");
        assert!(sdk.public_session_observation_state(session).ended);

        sdk.invoke_raw("start_session", json!({"session": session}))
            .await
            .expect("revive session");
        assert!(!sdk.public_session_observation_state(session).ended);

        sdk.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn public_observation_mirror_revives_an_implicit_transport_session() {
        let _runtime_guard = crate::test_runtime_lock().lock().await;
        let sdk = SdkAdapter::load(host_driver()).await.expect("SDK adapter");
        let transport_session = "adapter-implicit-transport";
        let implicit_args = || {
            json!({
                "_session_id": transport_session,
                "_transport_session_id": transport_session,
            })
        };

        let started = sdk
            .invoke_raw("start_session", implicit_args())
            .await
            .expect("start implicit session");
        assert_ne!(started["isError"], true);

        let ended = sdk
            .invoke_raw("end_session", implicit_args())
            .await
            .expect("end implicit session");
        assert_ne!(ended["isError"], true);
        assert!(sdk.is_session_ended(transport_session, Some(transport_session)));

        let revived = sdk
            .invoke_raw("start_session", implicit_args())
            .await
            .expect("revive implicit session");
        assert_ne!(revived["isError"], true);
        assert_eq!(revived["structuredContent"]["revived"], true);
        assert!(
            !sdk.is_session_ended(transport_session, Some(transport_session)),
            "successful implicit revival must clear the adapter's early tombstone"
        );

        sdk.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn runtime_owned_end_hook_updates_only_its_adapter() {
        let _runtime_guard = crate::test_runtime_lock().lock().await;
        let first = SdkAdapter::load(host_driver())
            .await
            .expect("first SDK adapter");
        let second = SdkAdapter::load(host_driver())
            .await
            .expect("second SDK adapter");
        let session = "same-public-label";

        for sdk in [&first, &second] {
            sdk.invoke_raw("start_session", json!({"session": session}))
                .await
                .expect("start same-label session");
        }

        let evicted = cua_driver_core::session::evict_idle_with_prefix(
            std::time::Duration::ZERO,
            &first.runtime_prefix,
        );
        assert_eq!(evicted, vec![format!("{}{session}", first.runtime_prefix)]);
        assert!(first.public_session_observation_state(session).ended);
        assert!(
            !second.public_session_observation_state(session).ended,
            "a private end hook must not tombstone another runtime's same public label"
        );

        first
            .invoke_raw("start_session", json!({"session": session}))
            .await
            .expect("revive first session");
        assert_eq!(first.revoke_all_sessions().await, 1);
        assert!(first.public_session_observation_state(session).ended);
        assert!(
            !second.public_session_observation_state(session).ended,
            "bulk revoke must remain scoped to the owning runtime"
        );

        first.shutdown().await.expect("shutdown first");
        second.shutdown().await.expect("shutdown second");
    }

    #[tokio::test]
    async fn end_session_reports_a_cleanup_failure_as_an_error() {
        let _runtime_guard = crate::test_runtime_lock().lock().await;
        let sdk = SdkAdapter::load(host_driver()).await.expect("SDK adapter");
        let session = "end-reports-cleanup-failure";
        let _hook = cua_driver_core::session::register_scoped_fallible_session_end_hook(
            "recording",
            move |ended| {
                if ended.ends_with(session) {
                    Err("cleanup failed".into())
                } else {
                    Ok(())
                }
            },
        );
        sdk.invoke_raw("start_session", json!({"session": session}))
            .await
            .expect("start session");

        let error = sdk
            .end_session(session)
            .await
            .expect_err("a failed end_session must not report a revoke");
        assert!(error.contains(session), "unexpected error: {error}");

        sdk.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn failed_end_preserves_an_existing_out_of_band_tombstone() {
        let _runtime_guard = crate::test_runtime_lock().lock().await;
        let sdk = SdkAdapter::load(host_driver()).await.expect("SDK adapter");
        let session = "failed-end-preserves-tombstone";
        sdk.invoke_raw("start_session", json!({"session": session}))
            .await
            .expect("start session");

        sdk.shutdown().await.expect("shutdown");
        assert!(sdk.public_session_observation_state(session).ended);
        assert!(sdk.end_session(session).await.is_err());
        assert!(
            sdk.public_session_observation_state(session).ended,
            "a failed in-band end must not erase an out-of-band tombstone"
        );
    }

    #[tokio::test]
    async fn host_and_operator_inventories_agree_except_the_owner_id() {
        let _runtime_guard = crate::test_runtime_lock().lock().await;
        let sdk = SdkAdapter::load(host_driver()).await.expect("SDK adapter");
        let session = "host-operator-inventory";
        sdk.invoke_raw("start_session", json!({"session": session}))
            .await
            .expect("start session");

        let find = |listed: &Value| {
            listed["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["session"] == session)
                .cloned()
                .unwrap_or_else(|| panic!("listing omitted {session}: {listed}"))
        };
        let host: Value =
            serde_json::from_str(&sdk.driver.list_host_sessions_json().await.unwrap()).unwrap();
        let mut host = find(&host);
        let mut operator = find(&sdk.operator_sessions_json());

        assert!(host.get("owner_short_id").is_none());
        let owner_short_id = operator
            .as_object_mut()
            .unwrap()
            .remove("owner_short_id")
            .expect("operator view carries owner_short_id");
        assert!(owner_short_id.as_str().is_some_and(|id| !id.is_empty()));
        for timer in ["started_seconds_ago", "idle_seconds", "expires_in_seconds"] {
            assert!(host[timer].is_u64() && operator[timer].is_u64(), "{timer}");
            host.as_object_mut().unwrap().remove(timer);
            operator.as_object_mut().unwrap().remove(timer);
        }
        assert_eq!(host, operator);
        assert_eq!(host["state"], "active");
        assert_eq!(host["client_kind"], "direct");
        assert_eq!(host["transport"], "daemon");

        sdk.end_session(session).await.expect("end session");
        sdk.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn tools_list_reflects_live_perception_availability_without_recreating_adapter() {
        use cua_driver_core::perception_client::{
            PerceptionClient, PerceptionClientHandle, PerceptionClientResolver,
            PerceptionWorkerConfig, ResolutionDeferred,
        };
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        static INSTALLED: AtomicBool = AtomicBool::new(false);
        static RESOLUTIONS: AtomicUsize = AtomicUsize::new(0);

        struct ToggleResolver;

        impl PerceptionClientResolver for ToggleResolver {
            fn fingerprint(&self) -> String {
                INSTALLED.load(Ordering::SeqCst).to_string()
            }

            fn resolve(&self) -> Result<PerceptionClient, ResolutionDeferred> {
                RESOLUTIONS.fetch_add(1, Ordering::SeqCst);
                if INSTALLED.load(Ordering::SeqCst) {
                    Ok(PerceptionClient::new(PerceptionWorkerConfig::new(
                        "/definitely/not/a/perception-worker",
                    ))
                    .unwrap())
                } else {
                    Ok(PerceptionClient::unavailable())
                }
            }
        }

        fn register_toggle_perception(registry: &mut cua_driver_core::tool::ToolRegistry) {
            registry
                .register_perception_tool(PerceptionClientHandle::live(Arc::new(ToggleResolver)));
        }

        let _runtime_guard = crate::test_runtime_lock().lock().await;
        INSTALLED.store(false, Ordering::SeqCst);
        RESOLUTIONS.store(0, Ordering::SeqCst);

        let driver =
            cua_driver_sdk::CuaDriver::create_for_host(cua_driver_sdk::DriverHostOptions {
                cursor: cursor_overlay::CursorConfig {
                    enabled: false,
                    ..cursor_overlay::CursorConfig::default()
                },
                host_owns_permission_ux: false,
                host_bundle_id: None,
                prepare_desktop_environment: false,
                register_host_tools: Some(register_toggle_perception),
                authorization_host: None,
                activity_observer: None,
            });
        let sdk = SdkAdapter::load(driver).await.expect("SDK adapter");
        let perception_description = |listed: &Value| {
            listed["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|tool| tool["name"] == "parse_visual_regions")
                .expect("parse_visual_regions is listed")["description"]
                .as_str()
                .unwrap()
                .to_owned()
        };

        let missing = perception_description(&sdk.tools_list().await);
        assert!(missing.starts_with("Not available now:"), "{missing}");
        let missing_daemon = perception_description(&sdk.daemon_tools_list().await);
        assert_eq!(missing_daemon, missing);
        let resolutions_before_admission = RESOLUTIONS.load(Ordering::SeqCst);
        let admission = ToolProvider::admission_inventory(sdk.as_ref());
        assert!(matches!(admission, std::borrow::Cow::Borrowed(_)));
        assert_eq!(
            RESOLUTIONS.load(Ordering::SeqCst),
            resolutions_before_admission,
            "admission_inventory must remain synchronous and zero-I/O"
        );

        INSTALLED.store(true, Ordering::SeqCst);
        let installed = perception_description(&sdk.tools_list().await);
        assert!(
            !installed.contains("Not available now"),
            "SdkAdapter::tools_list must reflect newly installed perception: {installed}"
        );
        assert_eq!(
            perception_description(&sdk.daemon_tools_list().await),
            installed
        );

        INSTALLED.store(false, Ordering::SeqCst);
        let removed = perception_description(&sdk.tools_list().await);
        assert!(
            removed.starts_with("Not available now:"),
            "SdkAdapter::tools_list must reflect removed perception: {removed}"
        );

        // Once the driver shuts down, live fetch fails and falls back to the
        // cached startup snapshot cleanly.
        sdk.shutdown().await.expect("shutdown");
        let fallback = perception_description(&sdk.tools_list().await);
        assert_eq!(fallback, missing);
    }
}
