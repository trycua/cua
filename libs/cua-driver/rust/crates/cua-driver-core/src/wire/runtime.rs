// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Transport routing is erased once, at the boundary around the entire driver.
use super::headless::Headless;
use super::*;
use crate::{
    browser::{BrowserEngine, BrowserPlatform},
    clipboard::ClipboardBackend,
    command::Call,
    config_tools::Settings,
    driver::{Driver, Life, PermissionUI, Permissions},
    health_report::{HealthCheckProvider, HealthReportTool},
    os::Os,
    perception_client::PerceptionClientHandle,
    perception_tools::Perception,
    policy::Policy,
    protocol::ToolResult,
    recording::{DispatchClick, RecordingSession, StopBy},
    session,
};
use futures_util::future::BoxFuture;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap},
    future::Future,
    ops::{Deref, DerefMut},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

type HostHandler = Box<
    dyn Fn(Call, Value, Option<Arc<DispatchClick>>) -> BoxFuture<'static, ToolResult> + Send + Sync,
>;
type Release = Box<dyn Fn(&str) + Send + Sync>;
type Probe<T> = Arc<dyn Fn(&T) -> Result<(), crate::os::Refusal> + Send + Sync>;

struct RuntimeCleanup(Box<dyn Fn() + Send + Sync>);

impl Drop for RuntimeCleanup {
    fn drop(&mut self) {
        (self.0)();
    }
}

#[derive(Default)]
pub struct Services {
    pub(crate) instance: String,
    defs: Vec<ToolDef>,
    pub(crate) operations: HashMap<String, Operation>,
    pub recording: Arc<RecordingSession>,
    pub(crate) settings: Option<Arc<Settings>>,
    pub(crate) clipboard: Option<Arc<dyn ClipboardBackend>>,
    pub(crate) ui: Option<Arc<dyn PermissionUI>>,
    pub permissions: Arc<Permissions>,
    pub(crate) browser: Option<Arc<BrowserEngine>>,
    pub(crate) health: Option<HealthReportTool>,
    pub(crate) perception: Option<Perception>,
    pub(crate) running_pids: Option<Arc<dyn Fn() -> Option<Vec<i64>> + Send + Sync>>,
    pub(crate) owned_resources: Vec<Release>,
    runtime_cleanups: Vec<RuntimeCleanup>,
    hooks: Vec<session::HookRegistration>,
    pub(crate) action_cursor: crate::window_observation::ActionCursor,
    pub(crate) host: HashMap<String, HostHandler>,
    pub lock_probe: Option<Probe<crate::screen_lock::LockScope>>,
    pub prompt_probe: Option<Probe<crate::command::Target>>,
}
impl Services {
    pub(crate) fn new(managed_floor: Policy) -> Self {
        Self {
            permissions: Arc::new(Permissions::new(managed_floor, Policy::allow_all(), None)),
            instance: uuid::Uuid::new_v4().simple().to_string(),
            ..Default::default()
        }
    }
    pub fn describe(&mut self, def: ToolDef) {
        self.defs.push(def)
    }
    fn contract(&mut self, name: &str) {
        self.describe(ToolDef::from_contract(
            &cua_driver_contract::tool_contract(name).expect("driver contract"),
        ))
    }
    pub fn get_def(&self, name: &str) -> Option<&ToolDef> {
        self.defs.iter().find(|d| d.name == name)
    }
    pub fn iter_defs(&self) -> impl Iterator<Item = (&str, &ToolDef)> {
        self.defs.iter().map(|d| (d.name.as_str(), d))
    }
    pub fn tool_names(&self) -> impl Iterator<Item = &str> {
        self.defs.iter().map(|d| d.name.as_str())
    }
    pub fn is_known_tool(&self, name: &str) -> bool {
        self.get_def(name).is_some()
    }
    pub fn retain_hook(&mut self, h: session::HookRegistration) {
        self.hooks.push(h)
    }
    pub fn on_session_end(&mut self, f: impl Fn(&str) + Send + Sync + 'static) {
        self.owned_resources.push(Box::new(f))
    }
    /// A cancelled call can leave native work running past shutdown. Release
    /// resources now and repeat the cleanup when the last driver owner drops.
    pub fn retain_runtime_cleanup(&mut self, cleanup: impl Fn() + Send + Sync + 'static) {
        self.runtime_cleanups
            .push(RuntimeCleanup(Box::new(cleanup)));
    }
    fn run_runtime_cleanups(&self) {
        for cleanup in &self.runtime_cleanups {
            (cleanup.0)();
        }
    }
    pub fn set_running_pids_resolver(
        &mut self,
        f: Arc<dyn Fn() -> Option<Vec<i64>> + Send + Sync>,
    ) {
        self.running_pids = Some(f)
    }
    #[doc(hidden)]
    pub fn running_pids_resolver(&self) -> Option<Arc<dyn Fn() -> Option<Vec<i64>> + Send + Sync>> {
        self.running_pids.clone()
    }
    pub fn register_handler<
        F: Fn(Value) -> R + Send + Sync + 'static,
        R: Future<Output = ToolResult> + Send + 'static,
    >(
        &mut self,
        def: ToolDef,
        f: F,
    ) {
        self.register_recorded_handler(def, move |v, _| f(v))
    }
    pub fn register_recorded_handler<
        F: Fn(Value, Option<Arc<DispatchClick>>) -> R + Send + Sync + 'static,
        R: Future<Output = ToolResult> + Send + 'static,
    >(
        &mut self,
        def: ToolDef,
        f: F,
    ) {
        self.register_call_handler(def, move |_, args, click| f(args, click))
    }
    pub fn register_call_handler<F, R>(&mut self, def: ToolDef, f: F)
    where
        F: Fn(Call, Value, Option<Arc<DispatchClick>>) -> R + Send + Sync + 'static,
        R: Future<Output = ToolResult> + Send + 'static,
    {
        self.operations.remove(&def.name);
        self.defs.retain(|d| d.name != def.name);
        self.host.insert(
            def.name.clone(),
            Box::new(move |call, v, c| Box::pin(f(call, v, c))),
        );
        self.describe(def)
    }
    pub(crate) async fn host_call(
        &self,
        name: &str,
        call: Call,
        args: &Value,
        click: Option<Arc<DispatchClick>>,
    ) -> ToolResult {
        let mut result = self.host[name](call, args.clone(), click).await;
        // Normalize successful host actions before recording. A bare error
        // gives no evidence that the host dispatched input.
        if result.action_record.is_none() && result.is_error != Some(true) {
            result.action_record = crate::action_record::ActionExecutionRecord::from_legacy(
                name,
                args,
                result.structured_content.as_ref().unwrap_or(&Value::Null),
            );
        }
        result
    }
    pub fn register_health(&mut self, provider: Arc<dyn HealthCheckProvider>) {
        let health = HealthReportTool::new(provider);
        self.describe(health.def().clone());
        self.health = Some(health)
    }
    pub fn register_browser(&mut self, platform: Arc<dyn BrowserPlatform>) {
        self.browser = Some(BrowserEngine::new(platform));
        self.defs.extend(crate::browser::definitions())
    }
    pub fn register_recording_tools(&mut self) {
        self.defs.extend(crate::recording::tools::definitions())
    }
    pub fn register_session_tools(&mut self) {
        for name in [
            "start_session",
            "get_session",
            "list_sessions",
            "end_session",
        ] {
            self.contract(name)
        }
        self.describe(crate::batch_tools::def());
    }
    pub fn register_perception_tool(&mut self, client: impl Into<PerceptionClientHandle>) {
        self.contract("parse_visual_regions");
        self.perception = Some(Perception {
            client: client.into(),
        });
    }
    pub fn input_conformance_violations(&self, open: &[&str]) -> Vec<String> {
        let mut violations = Vec::new();
        for def in &self.defs {
            let name = &def.name;
            let schema = advertised_runtime_input_schema(name, &def.input_schema);
            if schema["additionalProperties"] != false {
                if !open.contains(&name.as_str()) {
                    violations.push(format!("{name}: input schema is not closed"));
                }
                continue;
            }
            if schema.pointer("/properties/session").is_none() {
                violations.push(format!("{name}: input schema does not accept `session`"));
            }
            let properties = &schema["properties"];
            for field in schema["required"].as_array().into_iter().flatten() {
                let field = field.as_str().unwrap_or_default();
                if properties.get(field).is_none() {
                    violations.push(format!("{name}: required `{field}` is not advertised"));
                }
            }
        }
        violations
    }
}
pub(super) trait Factory: Send + Sync {
    fn services(&self) -> &Services;
    fn services_mut(&mut self) -> &mut Services;
    fn session(self: Arc<Self>, life: Life) -> Arc<dyn Bound>;
}
impl<B: Os> Factory for Driver<B> {
    fn services(&self) -> &Services {
        &self.services
    }
    fn services_mut(&mut self) -> &mut Services {
        &mut self.services
    }
    fn session(self: Arc<Self>, life: Life) -> Arc<dyn Bound> {
        self.open(life)
    }
}
pub struct Wire {
    pub(super) driver: Arc<dyn Factory>,
    pub(super) sessions: Mutex<BTreeMap<String, Arc<dyn Bound>>>,
    pub(super) prefix: String,
    running: AtomicBool,
    sweeper: std::sync::OnceLock<tokio::task::AbortHandle>,
}
impl Deref for Wire {
    type Target = Services;
    fn deref(&self) -> &Services {
        self.driver.services()
    }
}
impl DerefMut for Wire {
    fn deref_mut(&mut self) -> &mut Services {
        Arc::get_mut(&mut self.driver)
            .expect("finish configuration before serving requests")
            .services_mut()
    }
}
impl Default for Wire {
    fn default() -> Self {
        Self::new()
    }
}
impl Wire {
    #[cfg(test)]
    pub(crate) fn for_batch_probes() -> Self {
        Self::build(Headless {
            batch_probe: true,
            ..Default::default()
        })
    }
    #[cfg(test)]
    pub(crate) fn for_browser(
        engine: Arc<BrowserEngine>,
        provider: Option<Arc<dyn PermissionUI>>,
        direct: bool,
    ) -> Self {
        let mut w = Self::with_ui(provider);
        if direct {
            w.prefix.clear()
        }
        w.permissions = Arc::new(Permissions::new(
            Policy::allow_all(),
            Policy::allow_all(),
            Some(&engine),
        ));
        w.browser = Some(engine);
        w.defs.extend(crate::browser::definitions());
        w
    }
    pub fn for_process<E>(build: impl FnOnce() -> Result<Wire, E>) -> Result<Arc<Self>, E> {
        let wire = with_runtime_scope(uuid::Uuid::new_v4().simple().to_string(), build)?;
        Ok(wire.shared())
    }
    pub fn shared(self) -> Arc<Self> {
        let wire = Arc::new(self);
        wire.ensure_idle_sweep();
        wire
    }
    /// The daemon constructs its SDK before starting Tokio. In that case
    /// attach the sweep to the runtime serving the first request.
    pub fn ensure_idle_sweep(self: &Arc<Self>) {
        if self.sweeper.get().is_some() {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        self.sweeper.get_or_init(|| {
            let weak = Arc::downgrade(self);
            use std::time::Duration;
            let ttl = |key, default| {
                std::env::var(key)
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .filter(|v| *v > 0)
                    .map_or(default, Duration::from_secs)
            };
            let session_ttl = ttl(
                "CUA_DRIVER_RS_SESSION_IDLE_TTL_SECS",
                session::DEFAULT_SESSION_IDLE_TTL,
            );
            let recording_ttl = ttl(
                "CUA_DRIVER_RS_RECORDING_IDLE_TTL_SECS",
                Duration::from_secs(300),
            );
            let interval = session_ttl.min(recording_ttl).min(Duration::from_secs(30));
            handle
                .spawn(async move {
                    loop {
                        tokio::time::sleep(interval).await;
                        let Some(wire) = weak.upgrade() else { break };
                        if !wire.is_running() {
                            break;
                        }
                        // Finalizing a recording may join a video encoder.
                        let _ = tokio::task::spawn_blocking(move || {
                            wire.sweep(session_ttl);
                            let recording = &wire.recording;
                            if recording.is_armed() {
                                if let Some(id) = recording.current_state().generation {
                                    if recording.idle_for() >= recording_ttl {
                                        let _ = recording.stop(StopBy::Generation(id));
                                    }
                                }
                            }
                        })
                        .await;
                    }
                })
                .abort_handle()
        });
    }
    pub fn runtime_session_key(&self, label: &str) -> String {
        format!("{}{label}", self.prefix)
    }
    pub fn new() -> Self {
        Self::with_ui(None)
    }
    /// Advertise the portable menu contract without installing a native input handler.
    pub fn menu_stub(platform: cua_driver_contract::Platform) -> Self {
        let mut wire = Self::new();
        wire.describe(Operation::Menu.definition(platform));
        wire
    }
    pub fn with_ui(provider: Option<Arc<dyn PermissionUI>>) -> Self {
        let mut wire = Self::build(Headless::default());
        wire.ui = provider;
        wire
    }
    pub(crate) fn build<B: Os>(os: B) -> Self {
        let mut driver = Driver::new(os, Policy::allow_all());
        driver.services.permissions = Arc::new(
            Permissions::configured(None)
                .unwrap_or_else(|_| Permissions::new(Policy::default(), Policy::default(), None)),
        );
        driver.services.instance = current_dispatch_runtime_scope()
            .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
        let prefix = format!("__cua_runtime_{}:", driver.services.instance);

        Self {
            driver: Arc::new(driver),
            prefix,
            sessions: Default::default(),
            running: AtomicBool::new(true),
            sweeper: Default::default(),
        }
    }
    pub fn install_desktop<B: Os>(&mut self, os: B, clipboard: Arc<dyn ClipboardBackend>) {
        use Operation::*;
        let mut wire = Self::build(os.clone());
        wire.ui = self.ui.take();
        wire.recording.observe_with(Arc::new(os.clone()));
        wire.clipboard = Some(clipboard);
        let (after, extension) = match B::PLATFORM {
            cua_driver_contract::Platform::Linux => (Drag, ParallelDrag),
            cua_driver_contract::Platform::Macos => (Kill, AgentDisplay),
            cua_driver_contract::Platform::Windows => (Menu, WindowReport),
        };
        for op in [
            ListApps,
            ListWindows,
            Window,
            Launch,
            Kill,
            Activate,
            SetFrame,
            Menu,
            Click,
            Hover,
            Drag,
            TypeText,
            PressKey,
            SetValue,
            Scroll,
            Desktop,
            SetCursor,
            CursorState,
            Permissions,
        ] {
            if op == Desktop {
                wire.contract("clipboard_read");
                wire.contract("clipboard_write");
                wire.contract("active_context");
                wire.contract("browser_window_tabs");
                wire.contract("select_browser_tab");
                wire.contract("screen_lock")
            }
            for item in std::iter::once(op).chain((op == after).then_some(extension)) {
                wire.operations.insert(item.name().into(), item);
                wire.describe(item.definition(B::PLATFORM));
            }
        }
        wire.retain_runtime_cleanup(move || {
            if let Some(captures) = os.captures() {
                captures.retire_runtime();
            }
        });
        *self = wire;
    }
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }
    fn stop_admission(&self) {
        self.running.store(false, Ordering::Release);
        if let Some(task) = self.sweeper.get() {
            task.abort();
        }
    }
    pub async fn drain(&self) {
        self.stop_admission();
        let sessions: Vec<_> = self.sessions.lock().unwrap().values().cloned().collect();
        for s in &sessions {
            s.end(session::SessionEndReason::ProcessExit)
        }
        for s in sessions {
            s.life().wait().await
        }
        self.sessions.lock().unwrap().clear();
        crate::observations::retire_runtime_scope(&self.instance);
        if self.recording.is_armed() {
            let recording = self.recording.clone();
            let _ = tokio::task::spawn_blocking(move || recording.stop(StopBy::Anyone)).await;
        }
        self.run_runtime_cleanups();
    }
    pub fn shutdown(&self) {
        self.end_sessions();
        self.run_runtime_cleanups();
    }
    fn end_sessions(&self) {
        self.stop_admission();
        let sessions = std::mem::take(&mut *self.sessions.lock().unwrap());
        for s in sessions.into_values() {
            s.end(session::SessionEndReason::ProcessExit)
        }
        // A session with calls still in flight stops its own recording on drain.
        if self.recording.is_armed() && self.recording.current_state().owner.is_none() {
            crate::blocking::run_blocking_section(|| {
                let _ = self.recording.stop(StopBy::Anyone);
            });
        }
    }
    pub fn configure_permissions(&mut self, managed: Option<Policy>) -> Result<(), String> {
        let mut permissions = Permissions::configured(self.browser.as_ref())?;
        if let Some(policy) = managed {
            if std::env::var_os(crate::policy::MANAGED_POLICY_FILE_ENV).is_none() {
                permissions.managed_floor = Arc::new(policy);
            } else if std::env::var_os(crate::policy::POLICY_FILE_ENV).is_none() {
                // A launch ceiling can occupy the otherwise absent user floor.
                // Neither inherited document can ever be replaced by a client.
                let policy = Arc::new(policy);
                permissions.set_floor(Arc::new(move || policy.clone()));
            } else {
                return Err("both managed and user policies are already configured".into());
            }
        }
        self.permissions = Arc::new(permissions);
        Ok(())
    }
    pub fn set_policy(&self, policy: Policy) {
        self.permissions.local.set_policy(policy);
    }
    pub fn runtime_scope_key(&self) -> &str {
        &self.instance
    }
    pub fn tools_list(&self) -> Value {
        let policies = self.permissions.policies(&self.permissions.local);
        let tools: Vec<_> = self
            .defs
            .iter()
            .filter(|d| self.is_running() && policies.listable(&d.name))
            .map(ToolDef::to_list_entry)
            .collect();
        json!({"tools":tools,"capability_version":CAPABILITY_VERSION,"schema_version":TOOLS_LIST_SCHEMA_VERSION,"enforcement_adapters":enforcement_adapter_inventory_json()})
    }
    pub async fn tools_list_live(&self) -> Value {
        let mut list = self.tools_list();
        if let Some(perception) = &self.perception {
            if let Some(note) = perception.list_description_note().await {
                if let Some(e) = list["tools"]
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|e| e["name"] == "parse_visual_regions")
                {
                    e["description"] = json!(format!(
                        "{note} {}",
                        e["description"].as_str().unwrap_or_default()
                    ))
                }
            }
        }
        list
    }
}
impl Drop for Wire {
    fn drop(&mut self) {
        self.end_sessions()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn end_session_idle_expiry_and_disconnect_all_release_the_transport_hold() {
        use crate::engine::{act::tests::steps, observe::window::tests::Fake};
        use serde_json::json;
        let desk = Fake::<'l'>::default();
        let mut wire = Wire::build(desk.clone());
        wire.register_session_tools();
        wire.operations.insert("click".into(), Operation::Click);
        wire.describe(Operation::Click.definition(Fake::<'l'>::PLATFORM));
        for label in ["explicit", "idle", "disconnect"] {
            let transport = format!("client-{label}");
            let reply = wire
                .invoke_transport(
                    "click",
                    json!({
                        "session":label,"pid":1,"window_id":2,"x":2,"y":3,"hold":"down"
                    }),
                    Some(&transport),
                )
                .await;
            assert_ne!(reply.is_error, Some(true), "{reply:?}");
            match label {
                "explicit" => {
                    let end = wire
                        .invoke_transport("end_session", json!({"session":label}), Some(&transport))
                        .await;
                    assert_ne!(end.is_error, Some(true), "{end:?}");
                }
                "idle" => assert_eq!(
                    wire.sweep(std::time::Duration::ZERO),
                    [wire.runtime_session_key(label)]
                ),
                _ => assert_eq!(
                    session::end_trusted_adapter_transport(&wire.runtime_session_key(&transport)),
                    1
                ),
            }
            assert_eq!(steps(&desk), ["down left", "up left"]);
        }
        drop(wire);
        assert!(steps(&desk).is_empty());
    }

    #[tokio::test]
    async fn runtime_cleanups_run_at_shutdown_and_again_at_the_last_drop() {
        for drain in [true, false] {
            let mut wire = Wire::new();
            let held = Arc::new(AtomicBool::new(true));
            let resource = held.clone();
            wire.retain_runtime_cleanup(move || resource.store(false, Ordering::Relaxed));
            let retained = wire.driver.clone();
            assert!(held.load(Ordering::Relaxed));
            if drain {
                wire.drain().await;
            } else {
                wire.shutdown();
            }
            assert!(!held.load(Ordering::Relaxed));
            // A worker retained the driver and reacquired the resource.
            held.store(true, Ordering::Relaxed);
            drop(wire);
            assert!(held.load(Ordering::Relaxed));
            drop(retained);
            assert!(!held.load(Ordering::Relaxed));
        }
    }
}

thread_local! {static CONSTRUCTION_RUNTIME_SCOPE:std::cell::RefCell<Option<String>>=const{std::cell::RefCell::new(None)};}
pub fn current_dispatch_runtime_scope() -> Option<String> {
    CONSTRUCTION_RUNTIME_SCOPE.with(|s| s.borrow().clone())
}
#[doc(hidden)]
pub fn with_runtime_scope<T>(scope: String, action: impl FnOnce() -> T) -> T {
    struct RestoreScope(Option<String>);
    impl Drop for RestoreScope {
        fn drop(&mut self) {
            CONSTRUCTION_RUNTIME_SCOPE.with(|scope| {
                scope.replace(self.0.take());
            });
        }
    }
    let previous = CONSTRUCTION_RUNTIME_SCOPE.with(|current| current.replace(Some(scope)));
    let _restore = RestoreScope(previous);
    action()
}
