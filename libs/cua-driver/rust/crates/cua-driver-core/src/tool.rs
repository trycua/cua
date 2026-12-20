// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Tool trait and registry.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;

thread_local! {
    static CONSTRUCTION_RUNTIME_SCOPE: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

use crate::{
    dispatch_identity::{DispatchIdentity, RuntimeScope},
    protocol::{Content, ToolResult},
    recording::{now_ms, RecordingSession},
    recording_tools::{
        GetRecordingStateTool, ReplayRegistrySlot, ReplayTrajectoryTool, StartRecordingTool,
        StopRecordingTool,
    },
};

tokio::task_local! {
    /// Authorization inherited by nested registry dispatch such as trajectory
    /// replay. The value is installed only by a trusted runtime/session action
    /// surface; caller arguments and public session labels cannot influence it.
    static DISPATCH_AUTHORIZATION_CONTEXT:
        Arc<crate::session_authorization::EffectiveAuthorizationContext>;
    /// Adapter-proved per-call facts inherited by nested registry dispatch.
    /// This value is never populated from the caller's public JSON object.
    static DISPATCH_TRUSTED_INVOCATION_EVIDENCE: TrustedInvocationEvidence;
    /// Opaque generation for runtime-owned mutable resources. Nested
    /// dispatches inherit this key, while public arguments can never select it.
    static DISPATCH_RUNTIME_SCOPE: String;
    /// The physical desktop action this task dispatches.
    static DESKTOP_LEASE: DesktopLease;
}

/// Return the immutable authorization context bound to the current dispatch.
///
/// Resource adapters use this instead of consulting process-global
/// compatibility configuration. The value exists only while the canonical
/// registry chokepoint is executing a tool, including nested dispatch.
pub(crate) fn current_dispatch_authorization_context(
) -> Option<Arc<crate::session_authorization::EffectiveAuthorizationContext>> {
    DISPATCH_AUTHORIZATION_CONTEXT.try_with(Arc::clone).ok()
}

#[doc(hidden)]
pub fn current_dispatch_runtime_scope() -> Option<String> {
    DISPATCH_RUNTIME_SCOPE
        .try_with(Clone::clone)
        .ok()
        .or_else(|| CONSTRUCTION_RUNTIME_SCOPE.with(|scope| scope.borrow().clone()))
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

/// How long a call waits for the desktop lane once its holder is a worker
/// whose call already ended. It matches the base budget of one foreground
/// input call, so a waiting call never outlasts its own budget behind it.
const STALE_LANE_WAIT: Duration = Duration::from_secs(12);

/// What a call's input is serialized on: the process-wide desktop, or text
/// input to one process. Each refuses with `input_busy` and its own `lane`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lane {
    Desktop,
    Pid(i64),
}

impl Lane {
    /// The pid lane a call needs: `type_text` to one process. Desktop-scoped
    /// text input has no stable process identity and takes only the desktop.
    fn for_text_input(tool_name: &str, args: &Value) -> Option<Self> {
        if tool_name != "type_text" {
            return None;
        }
        args.get("pid")
            .and_then(Value::as_i64)
            .filter(|pid| *pid > 0)
            .map(Lane::Pid)
    }

    fn busy_refusal(self) -> ToolResult {
        let (message, lane) = match self {
            Lane::Desktop => (
                "a previous call's input is still finishing: its call ended, but its worker still holds the desktop; retry once it has stopped".to_owned(),
                serde_json::json!({"kind": "desktop"}),
            ),
            Lane::Pid(pid) => (
                format!("text input is already active for pid {pid}"),
                serde_json::json!({"kind": "pid", "pid": pid}),
            ),
        };
        ToolResult::error(message.clone()).with_structured(serde_json::json!({
            "status": "refused",
            "refusal": {
                "code": "input_busy",
                "message": message,
                "lane": lane,
            }
        }))
    }
}

/// A call's admission to the input lanes it needs. It is taken after
/// consent, so a call still being authorized holds no lane, and released
/// as one once the call's physical action returns.
///
/// The order is fixed so no two calls can wait on each other:
///
/// 1. [`Lane::Pid`] first. Claiming it never waits for its holder: a busy
///    pid is refused at once.
/// 2. [`Lane::Desktop`] last. It is the only lane that waits, and a call may
///    wait for it while holding a pid lane. That cannot deadlock, because
///    no call ever waits for a pid lane.
///
/// Browser tools take neither lane: they are not physical desktop actions,
/// so [`requires_desktop_coordination`] is false for them. The browser
/// operations that mutate a tab serialize on the browser engine's
/// `MutationGates` instead. Nothing takes the desktop lane and then a
/// browser gate.
#[derive(Default)]
struct InputAdmission {
    pid: Option<PidLane>,
    desktop: Option<DesktopCall>,
}

impl InputAdmission {
    /// Admit the call to `lane`. A pid lane refuses at once while other text
    /// input to that process runs. The desktop lane waits its turn, and
    /// refuses only behind a worker that outlived its call.
    async fn admit(&mut self, lane: Lane) -> Result<(), ToolResult> {
        match lane {
            Lane::Pid(pid) => self.pid = Some(PidLane::claim(pid)?),
            Lane::Desktop => self.desktop = Some(DesktopCall::acquire().await?),
        }
        Ok(())
    }
}

fn active_text_input_pids() -> &'static Mutex<HashSet<i64>> {
    static ACTIVE: OnceLock<Mutex<HashSet<i64>>> = OnceLock::new();
    ACTIVE.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Text input to one process, released on drop.
#[derive(Debug)]
struct PidLane(i64);

impl PidLane {
    fn claim(pid: i64) -> Result<Self, ToolResult> {
        let mut active = active_text_input_pids()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !active.insert(pid) {
            return Err(Lane::Pid(pid).busy_refusal());
        }
        Ok(Self(pid))
    }
}

impl Drop for PidLane {
    fn drop(&mut self) {
        active_text_input_pids()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.0);
    }
}

/// The process-wide physical input lane: one desktop action at a time.
struct DesktopLane {
    lock: Arc<tokio::sync::Mutex<()>>,
    state: Arc<Mutex<LaneState>>,
    orphaned: Arc<tokio::sync::Notify>,
    generations: AtomicU64,
    stale_wait: Duration,
}

/// Who holds the desktop lane. Only [`DesktopLane::acquire`], the drop of
/// the call's [`DesktopCall`] and the drop of the hold's last
/// [`DesktopLease`] change it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LaneState {
    Free,
    /// The call that took hold `gen` is still running.
    Held {
        gen: u64,
    },
    /// Hold `gen`'s call ended at `since`, but a worker it started, or
    /// cleanup that worker handed off, still holds a lease.
    Orphaned {
        gen: u64,
        since: tokio::time::Instant,
    },
}

fn desktop_lane() -> &'static DesktopLane {
    static LANE: OnceLock<DesktopLane> = OnceLock::new();
    LANE.get_or_init(|| DesktopLane::new(STALE_LANE_WAIT))
}

fn lock_state(state: &Mutex<LaneState>) -> std::sync::MutexGuard<'_, LaneState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl DesktopLane {
    fn new(stale_wait: Duration) -> Self {
        Self {
            lock: Arc::new(tokio::sync::Mutex::new(())),
            state: Arc::new(Mutex::new(LaneState::Free)),
            orphaned: Arc::default(),
            generations: AtomicU64::new(0),
            stale_wait,
        }
    }

    /// Wait for the lane. Waiting behind a call still running is ordinary
    /// serialization; waiting behind a worker that outlived its call gives
    /// up after `stale_wait` with an `input_busy` refusal.
    async fn acquire(&self) -> Result<DesktopCall, ToolResult> {
        // Avoid yielding the dispatch task when the process-wide input
        // lane is uncontended. On Windows, that yield creates a window in
        // which the foreground target can lose keyboard eligibility
        // between the fixture's focus proof and SendInput. Contended
        // runtimes still wait and serialize through the same mutex.
        let guard = match self.lock.clone().try_lock_owned() {
            Ok(guard) => guard,
            Err(_) => {
                let wait = self.lock.clone().lock_owned();
                tokio::pin!(wait);
                loop {
                    // The call can drop just before we park. Register
                    // first and wait for a real release or orphan deadline.
                    let dropped = self.orphaned.notified();
                    let state = *lock_state(&self.state);
                    if let LaneState::Orphaned { since, .. } = state {
                        if tokio::time::Instant::now() >= since + self.stale_wait {
                            return Err(Lane::Desktop.busy_refusal());
                        }
                        tokio::select! {
                            guard = &mut wait => break guard,
                            _ = tokio::time::sleep_until(since + self.stale_wait) => {}
                        }
                    } else {
                        tokio::select! {
                            guard = &mut wait => break guard,
                            _ = dropped => {}
                        }
                    }
                }
            }
        };
        let lease = self.hold(guard);
        if std::ptr::eq(self, desktop_lane()) {
            crate::desktop_state::desktop().supersede();
        }
        Ok(DesktopCall(Some(lease)))
    }

    fn hold(&self, guard: tokio::sync::OwnedMutexGuard<()>) -> DesktopLease {
        let gen = self.generations.fetch_add(1, Ordering::Relaxed) + 1;
        *lock_state(&self.state) = LaneState::Held { gen };
        DesktopLease(Arc::new(HeldLane {
            state: self.state.clone(),
            orphaned: self.orphaned.clone(),
            gen,
            _guard: guard,
        }))
    }

    #[cfg(test)]
    fn state(&self) -> LaneState {
        *lock_state(&self.state)
    }
}

struct HeldLane {
    state: Arc<Mutex<LaneState>>,
    orphaned: Arc<tokio::sync::Notify>,
    gen: u64,
    _guard: tokio::sync::OwnedMutexGuard<()>,
}

impl Drop for HeldLane {
    fn drop(&mut self) {
        // Runs before `_guard` unlocks the lane for the next holder, so the
        // state is still this hold's.
        let mut state = lock_state(&self.state);
        debug_assert!(matches!(
            *state,
            LaneState::Held { gen } | LaneState::Orphaned { gen, .. } if gen == self.gen
        ));
        *state = LaneState::Free;
    }
}

/// One physical desktop action's hold on the process-wide input lane, freed
/// once every clone is dropped. A platform worker that outlives its call (it
/// timed out, or its caller went away) keeps a clone, as does any cleanup it
/// hands off, so the next desktop action waits until both have stopped
/// instead of overlapping their late input, for at most [`STALE_LANE_WAIT`].
#[derive(Clone)]
pub struct DesktopLease(Arc<HeldLane>);

impl DesktopLease {
    /// Late background reactions may act only on a still-idle desktop.
    pub(crate) fn try_claim() -> Option<Self> {
        let lane = desktop_lane();
        lane.lock
            .clone()
            .try_lock_owned()
            .ok()
            .map(|g| lane.hold(g))
    }

    /// The lease of the desktop action this task runs, if it holds one.
    pub fn current() -> Option<Self> {
        DESKTOP_LEASE.try_with(Clone::clone).ok()
    }
}

/// The dispatching call's own hold on the desktop lane. Dropping it while a
/// worker still holds a [`DesktopLease`] clone orphans the hold.
pub struct DesktopCall(Option<DesktopLease>);

impl DesktopCall {
    /// Wait for the process-wide input lane, or refuse with `input_busy`
    /// once a worker that outlived its call has held it too long.
    pub async fn acquire() -> Result<Self, ToolResult> {
        desktop_lane().acquire().await
    }

    /// Run `action` as the desktop action holding this lane, so that
    /// [`DesktopLease::current`] returns it.
    pub async fn scope<F: std::future::Future>(&self, action: F) -> F::Output {
        let lease = self
            .0
            .clone()
            .expect("a call holds its lease until it drops");
        DESKTOP_LEASE.scope(lease, action).await
    }
}

impl Drop for DesktopCall {
    fn drop(&mut self) {
        let Some(DesktopLease(held)) = self.0.take() else {
            return;
        };
        let (state, gen, orphaned) = (held.state.clone(), held.gen, held.orphaned.clone());
        // If this was the hold's last lease, the lane is free now, and a
        // successor may already hold it. If it was not, a worker still holds
        // the lane, unless it stopped since: then its drop freed it.
        drop(held);
        let mut state = lock_state(&state);
        if matches!(*state, LaneState::Held { gen: current } if current == gen) {
            *state = LaneState::Orphaned {
                gen,
                since: tokio::time::Instant::now(),
            };
            orphaned.notify_waiters();
        }
    }
}

pub use cua_driver_contract::{CAPABILITY_VERSION, TOOLS_LIST_SCHEMA_VERSION};

/// Metadata for a single tool.
#[derive(Debug, Clone)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub read_only: bool,
    pub destructive: bool,
    pub idempotent: bool,
    pub open_world: bool,
}

impl ToolDef {
    /// Build the runtime MCP definition from a canonical client contract.
    /// Only migrated tools use this bridge; platform-specific tools continue
    /// to own their live schemas until they can pass parity checks.
    pub fn from_contract(contract: &cua_driver_contract::ToolContract) -> Self {
        assert_eq!(
            contract.schema_mode,
            cua_driver_contract::SchemaMode::CanonicalRuntime,
            "portable subset contracts cannot replace live runtime schemas"
        );
        Self {
            name: contract.name.clone(),
            description: contract.description.clone(),
            input_schema: contract.input_schema.clone(),
            read_only: contract.annotations.read_only,
            destructive: contract.annotations.destructive,
            idempotent: contract.annotations.idempotent,
            open_world: contract.annotations.open_world,
        }
    }

    pub fn to_list_entry(&self) -> Value {
        // `capabilities` is always emitted (even when empty) so consumers
        // can rely on the key existing. Additive only — old consumers
        // that ignore the field keep working unchanged.
        //
        // Published SDK tools resolve capabilities from their typed Rust
        // contract. The legacy map remains only for runtime-only tools.
        let input_schema = advertised_runtime_input_schema(&self.name, &self.input_schema);
        let caps = advertised_capabilities_for(&self.name, &input_schema);
        let risk = crate::authorization::risk_metadata_json(&self.name);
        // Tools that most often need a guide point at `get_guide`, so an agent
        // that never reads the skill still learns where the guidance lives.
        let deprecation = crate::deprecation::lookup(&self.name);
        let description = match crate::guide::description_hint(&self.name) {
            Some(hint) => format!("{} {hint}", self.description),
            None => self.description.clone(),
        };
        let description = match deprecation {
            Some(entry) => format!("{} {description}", entry.description_prefix()),
            None => description,
        };
        let mut entry = serde_json::json!({
            "name": self.name,
            "description": description,
            "inputSchema": input_schema,
            "annotations": {
                "readOnlyHint": self.read_only,
                "destructiveHint": self.destructive,
                "idempotentHint": self.idempotent,
                "openWorldHint": self.open_world,
            },
            "capabilities": caps,
            "risk": risk,
        });
        if let Some(entry_deprecation) = deprecation {
            entry
                .as_object_mut()
                .expect("tool list entry is an object")
                .insert("deprecated".into(), entry_deprecation.list_marker());
        }
        // Advertise the refusal envelope alongside the success shape. MCP
        // holds every `structuredContent` we emit — refusals included — to
        // the advertised schema, and a success-only schema made strict
        // clients discard our refusal message in favour of a schema error.
        // The `tools/call` boundary answers from the same lookup, so what a
        // client is promised and what it is held to cannot drift.
        if let Some(output_schema) = cua_driver_contract::advertised_tool_output_schema(&self.name)
        {
            entry
                .as_object_mut()
                .expect("tool list entry is an object")
                .insert("outputSchema".into(), output_schema);
        }
        entry
    }
}

/// The argument names absent from the tool's advertised closed schema, as one
/// refusal message that also lists the accepted names, so the caller can fix
/// every name in one retry instead of guessing one at a time.
fn unknown_argument(def: &ToolDef, args: &Value) -> Option<String> {
    let schema = advertised_runtime_input_schema(&def.name, &def.input_schema);
    if schema["additionalProperties"] != false {
        return None;
    }
    let properties = schema.get("properties").and_then(Value::as_object);
    let unknown: Vec<&str> = args
        .as_object()?
        .keys()
        .filter(|name| !properties.is_some_and(|properties| properties.contains_key(*name)))
        .map(String::as_str)
        .collect();
    if unknown.is_empty() {
        return None;
    }
    // A direct action named by role/name: that targeting lives in run_steps.
    const NAME_TARGET: &[&str] = &["role", "name", "label", "app", "window", "nth"];
    let name_targeted = crate::batch_tools::BATCHABLE_TOOLS.contains(&def.name.as_str())
        && unknown.iter().all(|name| NAME_TARGET.contains(name));
    let accepted: Vec<&str> = properties
        .map(|properties| {
            properties
                .keys()
                .map(String::as_str)
                .filter(|name| *name != "session")
                .collect()
        })
        .unwrap_or_default();
    let noun = if unknown.len() == 1 {
        "argument"
    } else {
        "arguments"
    };
    let hint = if name_targeted {
        format!(
            ". To target by role/name/app/window, send the same arguments as one run_steps \
             step: run_steps {{\"steps\":[{{\"{}\": {{...}}}}]}}",
            def.name
        )
    } else {
        String::new()
    };
    Some(format!(
        "{noun} {}; accepted: {}{hint}",
        unknown.join(", "),
        accepted.join(", ")
    ))
}

/// Rewrite argument spellings models guess into the advertised ones, before
/// the closed schema is checked. Shared by dispatch and `run_steps` step
/// validation, so a batch step accepts what a direct call accepts. `Err` is a
/// refusal detail for an alias that cannot be translated.
pub(crate) fn normalize_argument_aliases(tool_name: &str, args: &mut Value) -> Result<(), String> {
    if cfg!(target_os = "linux") && tool_name == "set_value" {
        if let Some(value @ Value::Number(_)) = args.get_mut("value") {
            *value = Value::String(value.to_string());
        }
    }
    normalize_zoom_args(tool_name, args);
    normalize_key_args(tool_name, args);
    normalize_menu_args(tool_name, args);
    normalize_scroll_args(tool_name, args)?;
    validate_window_state_args(tool_name, args)?;
    normalize_set_config_args(tool_name, args)
}

/// Backends clamp the legacy `max_dimension` cap to 1, so a 0 the schema
/// forbids would return a 1x1 capture (#8010). Zero is native resolution only
/// for `max_image_dimension`.
fn validate_window_state_args(tool_name: &str, args: &Value) -> Result<(), String> {
    if tool_name != "get_window_state" {
        return Ok(());
    }
    match args.get("max_dimension") {
        None | Some(Value::Null) => Ok(()),
        Some(value)
            if value
                .as_u64()
                .is_some_and(|cap| (1..=u64::from(u32::MAX)).contains(&cap)) =>
        {
            Ok(())
        }
        Some(_) => Err("max_dimension must be an integer between 1 and 4294967295".into()),
    }
}

/// `{key, value}` is unadvertised; rewrite it before the closed schema rejects `key`.
fn normalize_set_config_args(tool_name: &str, args: &mut Value) -> Result<(), String> {
    let Some(object) = args.as_object_mut().filter(|_| tool_name == "set_config") else {
        return Ok(());
    };
    match (object.remove("key"), object.remove("value")) {
        (None, None) => Ok(()),
        (Some(Value::String(key)), Some(value))
            if !key.starts_with('_') && !matches!(key.as_str(), "key" | "value" | "session") =>
        {
            object.insert(key, value);
            Ok(())
        }
        (Some(Value::String(key)), Some(_)) => Err(format!("key '{key}' is reserved")),
        (Some(_), _) => Err("key requires an exact value".into()),
        (None, Some(_)) => Err("value requires an exact key".into()),
    }
}

/// `invoke_menu` takes `path` as a list of labels. Models also send
/// `menu_path`, a JSON-encoded list, or one "File > Save As..." string.
fn normalize_menu_args(tool_name: &str, args: &mut Value) {
    if tool_name != "invoke_menu" {
        return;
    }
    let Some(arguments) = args.as_object_mut() else {
        return;
    };
    if !arguments.contains_key("path") {
        if let Some(alias) = ["menu_path", "menu", "items"]
            .iter()
            .find(|alias| arguments.contains_key(**alias))
        {
            let value = arguments.remove(*alias).expect("present");
            arguments.insert("path".to_owned(), value);
        }
    }
    let Some(Value::String(text)) = arguments.get("path") else {
        return;
    };
    let text = text.trim();
    let labels: Vec<String> = match serde_json::from_str::<Vec<String>>(text) {
        Ok(labels) => labels,
        Err(_) => text
            .split(['>', '→'])
            .map(str::trim)
            .filter(|label| !label.is_empty())
            .map(str::to_owned)
            .collect(),
    };
    if !labels.is_empty() {
        arguments.insert(
            "path".to_owned(),
            Value::Array(labels.into_iter().map(Value::String).collect()),
        );
    }
}

/// The JSON types a property schema admits, from `type` (a string or a list)
/// and the `type` of each `anyOf`/`oneOf` branch. Empty when the schema
/// declares none.
fn declared_types(schema: &Value) -> Vec<&str> {
    fn add<'v>(types: &mut Vec<&'v str>, value: Option<&'v Value>) {
        match value {
            Some(Value::String(name)) => types.push(name.as_str()),
            Some(Value::Array(names)) => types.extend(names.iter().filter_map(Value::as_str)),
            _ => {}
        }
    }
    let mut types = Vec::new();
    add(&mut types, schema.get("type"));
    for key in ["anyOf", "oneOf"] {
        if let Some(branches) = schema.get(key).and_then(Value::as_array) {
            for branch in branches {
                add(&mut types, branch.get("type"));
            }
        }
    }
    types
}

/// Models sometimes send scalars as strings (`"include_screenshot": "false"`,
/// `"observe": "true"`, `"pid": "4211"`). A tool reading `as_bool()` would
/// silently take `"false"` as absent and use the default, which is the
/// opposite of what was asked. Rewrite a top-level string argument into the
/// boolean, integer or number its schema declares, but only when the schema
/// does not also admit a string, so no string-valued field is reinterpreted.
pub(crate) fn coerce_string_scalars(schema: &Value, args: &mut Value) {
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return;
    };
    let Some(arguments) = args.as_object_mut() else {
        return;
    };
    for (name, value) in arguments.iter_mut() {
        let Value::String(text) = value else {
            continue;
        };
        let Some(property) = properties.get(name) else {
            continue;
        };
        let types = declared_types(property);
        if types.is_empty() || types.contains(&"string") {
            continue;
        }
        let text = text.trim();
        let coerced = if types.contains(&"boolean") && text.eq_ignore_ascii_case("true") {
            Some(Value::Bool(true))
        } else if types.contains(&"boolean") && text.eq_ignore_ascii_case("false") {
            Some(Value::Bool(false))
        } else if types.contains(&"integer") {
            text.parse::<i64>()
                .map(Value::from)
                .or_else(|_| text.parse::<u64>().map(Value::from))
                .ok()
        } else if types.contains(&"number") {
            text.parse::<f64>()
                .ok()
                .filter(|number| number.is_finite())
                .and_then(|number| serde_json::Number::from_f64(number).map(Value::Number))
        } else {
            None
        };
        if let Some(coerced) = coerced {
            *value = coerced;
        }
    }
}

/// Key spellings models reach for that every platform's key table spells
/// differently. Only unambiguous renames: `delete` itself means backspace on
/// macOS and forward delete elsewhere, so it is left alone.
fn canonical_key_name(key: &str) -> Option<&'static str> {
    let folded: String = key
        .chars()
        .filter(|c| !matches!(c, '_' | '-' | ' '))
        .flat_map(char::to_lowercase)
        .collect();
    Some(match folded.as_str() {
        "pagedown" | "pgdn" | "pgdown" | "pagedn" => "pagedown",
        "pageup" | "pgup" => "pageup",
        "arrowleft" | "leftarrow" => "left",
        "arrowright" | "rightarrow" => "right",
        "arrowup" | "uparrow" => "up",
        "arrowdown" | "downarrow" => "down",
        "forwarddelete" | "fwddelete" | "deleteforward" => {
            if cfg!(target_os = "macos") {
                "forward_delete"
            } else {
                "delete"
            }
        }
        _ => return None,
    })
}

/// `press_key` takes one key plus `modifiers`, `hotkey` a list of keys.
/// Rewrite the shapes models send instead: a combination in `key`
/// ("shift+Right" becomes key "Right" with modifiers ["shift"]), `hotkey`
/// keys as one "cmd+s" string, and spellings such as "Page_Down".
fn normalize_key_args(tool_name: &str, args: &mut Value) {
    let Some(arguments) = args.as_object_mut() else {
        return;
    };
    match tool_name {
        "press_key" => {
            let Some(key) = arguments
                .get("key")
                .and_then(Value::as_str)
                .map(str::to_owned)
            else {
                return;
            };
            let mut key = key.trim().to_owned();
            if key.chars().count() > 1 && key.contains('+') && !key.ends_with('+') {
                let parts: Vec<String> =
                    key.split('+').map(|part| part.trim().to_owned()).collect();
                if parts.iter().all(|part| !part.is_empty()) {
                    let (modifiers, last) = parts.split_at(parts.len() - 1);
                    let existing = arguments
                        .get("modifiers")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let mut merged: Vec<Value> = existing;
                    for modifier in modifiers {
                        let modifier = Value::String(modifier.to_lowercase());
                        if !merged.contains(&modifier) {
                            merged.push(modifier);
                        }
                    }
                    arguments.insert("modifiers".to_owned(), Value::Array(merged));
                    key = last[0].clone();
                }
            }
            if let Some(canonical) = canonical_key_name(&key) {
                key = canonical.to_owned();
            }
            arguments.insert("key".to_owned(), Value::String(key));
        }
        "hotkey" => {
            if let Some(Value::String(combo)) = arguments.get("keys") {
                let keys: Vec<Value> = combo
                    .split('+')
                    .map(str::trim)
                    .filter(|part| !part.is_empty())
                    .map(|part| Value::String(part.to_owned()))
                    .collect();
                arguments.insert("keys".to_owned(), Value::Array(keys));
            }
            if let Some(Value::Array(keys)) = arguments.get_mut("keys") {
                for key in keys.iter_mut() {
                    if let Some(canonical) = key.as_str().and_then(canonical_key_name) {
                        *key = Value::String(canonical.to_owned());
                    }
                }
            }
        }
        _ => {}
    }
}

/// A larger `dx`/`dy` magnitude than this many notches is read as pixels.
const SCROLL_MAX_NOTCHES: f64 = 50.0;
/// Pixels per wheel notch when `dx`/`dy` is given in pixels (a Chromium
/// wheel notch scrolls about 100 px).
const SCROLL_PIXELS_PER_NOTCH: f64 = 100.0;

/// `scroll` takes `direction` plus `amount` (wheel notches) on every platform.
/// Models reach for signed `dx`/`dy` deltas (sometimes as strings), so
/// translate them: positive `dy` scrolls down and positive `dx` right, as in
/// DOM `scrollBy` and wheel `deltaY`. A magnitude up to 50 counts notches; a
/// larger one is pixels at 100 px per notch, clamped to 50 notches. An
/// explicit `direction` (and `amount`) wins over `dx`/`dy`.
fn normalize_scroll_args(tool_name: &str, args: &mut Value) -> Result<(), String> {
    if tool_name != "scroll" {
        return Ok(());
    }
    let Some(arguments) = args.as_object_mut() else {
        return Ok(());
    };
    let read = |value: Option<Value>| -> Result<f64, String> {
        match value {
            None | Some(Value::Null) => Ok(0.0),
            Some(value) => value
                .as_f64()
                .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
                .filter(|number: &f64| number.is_finite())
                .ok_or_else(|| format!("dx/dy must be numbers, got {value}")),
        }
    };
    if !arguments.contains_key("dx") && !arguments.contains_key("dy") {
        return Ok(());
    }
    let dx = read(arguments.remove("dx"))?;
    let dy = read(arguments.remove("dy"))?;
    if arguments.contains_key("direction") {
        return Ok(());
    }
    let (direction, delta) = match (dx != 0.0, dy != 0.0) {
        (true, true) => {
            return Err(format!(
                "scroll moves along one axis per call, got dx={dx} and dy={dy}. Pass only dx or \
                 dy (or direction and amount), or use two scroll steps in run_steps."
            ))
        }
        (false, false) => {
            return Err(
                "dx and dy are both 0, so there is nothing to scroll. Pass direction \
                 (up, down, left or right) and amount (wheel notches). To hover without \
                 scrolling, use move_cursor."
                    .to_owned(),
            )
        }
        (false, true) => (if dy > 0.0 { "down" } else { "up" }, dy),
        (true, false) => (if dx > 0.0 { "right" } else { "left" }, dx),
    };
    let magnitude = delta.abs();
    let notches = if magnitude <= SCROLL_MAX_NOTCHES {
        magnitude
    } else {
        magnitude / SCROLL_PIXELS_PER_NOTCH
    };
    let notches = notches.round().clamp(1.0, SCROLL_MAX_NOTCHES) as u64;
    arguments.insert("direction".to_owned(), Value::String(direction.to_owned()));
    arguments
        .entry("amount")
        .or_insert_with(|| serde_json::json!(notches));
    Ok(())
}

/// `zoom` takes a region as two corners (`x1,y1`-`x2,y2`). Models reach for
/// `x, y, width, height` (and pass numbers as strings), so rewrite that shape
/// into corners before the closed schema is checked. Explicit corners win.
fn normalize_zoom_args(tool_name: &str, args: &mut Value) {
    if tool_name != "zoom" {
        return;
    }
    let Some(arguments) = args.as_object_mut() else {
        return;
    };
    for key in [
        "x1", "y1", "x2", "y2", "x", "y", "width", "height", "w", "h",
    ] {
        if let Some(number) = arguments
            .get(key)
            .and_then(Value::as_str)
            .and_then(|text| text.trim().parse::<f64>().ok())
        {
            arguments.insert(key.to_owned(), serde_json::json!(number));
        }
    }
    for (short, long) in [("w", "width"), ("h", "height")] {
        if !arguments.contains_key(long) {
            if let Some(value) = arguments.remove(short) {
                arguments.insert(long.to_owned(), value);
            }
        }
    }
    let num = |arguments: &serde_json::Map<String, Value>, key: &str| {
        arguments.get(key).and_then(Value::as_f64)
    };
    for (origin, extent, first, second) in [("x", "width", "x1", "x2"), ("y", "height", "y1", "y2")]
    {
        if arguments.contains_key(first) || arguments.contains_key(second) {
            continue;
        }
        if let (Some(start), Some(size)) = (num(arguments, origin), num(arguments, extent)) {
            arguments.remove(origin);
            arguments.remove(extent);
            arguments.insert(first.to_owned(), serde_json::json!(start));
            arguments.insert(second.to_owned(), serde_json::json!(start + size));
        }
    }
}

pub(crate) fn advertised_runtime_input_schema(tool_name: &str, schema: &Value) -> Value {
    let mut schema = schema.clone();
    if tool_name == "get_window_state" {
        crate::tool_schema::refresh_window_timeout(&mut schema);
    }
    let closed = schema["additionalProperties"] == false;
    let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) else {
        return schema;
    };
    // Dispatch reads `session` for every tool, so every closed schema must admit it.
    if closed {
        properties
            .entry("session")
            .or_insert_with(crate::tool_schema::session_schema);
    }
    // Dispatch reads `post_action_wait` for every action that waits for the
    // post-action window-change report (see `crate::post_action_wait`).
    if crate::post_action_wait::accepts(tool_name) {
        properties
            .entry(crate::post_action_wait::POST_ACTION_WAIT_ARG)
            .or_insert_with(crate::post_action_wait::schema);
    }
    // Dispatch checks `ui_tree_revision` before delivery (see
    // `crate::ui_tree_revision`).
    if crate::ui_tree_revision::accepts(tool_name) {
        properties
            .entry(crate::ui_tree_revision::UI_TREE_REVISION_ARG)
            .or_insert_with(crate::ui_tree_revision::schema);
    }
    if !crate::action_target::supports_typed_target(tool_name) {
        return schema;
    }
    if let Some(portable) = cua_driver_contract::tool_contract(tool_name) {
        if let Some(portable_properties) = portable
            .input_schema
            .get("properties")
            .and_then(Value::as_object)
        {
            if let Some(field_schema) = portable_properties.get("target") {
                properties.insert("target".into(), field_schema.clone());
            }
        }
    }
    schema
}

/// Tools renamed before 0.35.0, as (old name, new name). The old name still
/// dispatches to the new tool, but it is not registered, so tools/list shows
/// only the new name, and its result ends with a one-line deprecation note.
/// To be removed in a future release.
pub const RENAMED_TOOLS: &[(&str, &str)] = &[("run_actions", crate::batch_tools::RUN_STEPS_TOOL)];

/// `~/.cua-driver/config.json` key that turns `run_script` off when `true`.
pub const DISABLE_CONFIG_KEY: &str = "disable_run_script";
/// Legacy `~/.cua-driver/config.json` key. `false` turns `run_script` off;
/// `true` changes nothing.
pub const LEGACY_CONFIG_KEY: &str = "experimental_script";

/// The current name of a renamed tool, or `None` when `name` is not an old name.
pub fn renamed_tool(name: &str) -> Option<&'static str> {
    RENAMED_TOOLS
        .iter()
        .find(|(old, _)| *old == name)
        .map(|(_, new)| *new)
}

fn deprecated_name_note(old: &str, new: &str) -> String {
    format!("Note: `{old}` is deprecated and will be removed in a future release; call `{new}` instead.")
}

/// Centralised tool name → capability tokens map. Lookup is by name so
/// platform-specific tool modules don't have to declare their own
/// capabilities — keeps the additive-only contract tight and avoids
/// merge collisions with sibling agents touching the same tool files.
///
/// ### Vocabulary
/// Capability strings are dotted-namespace tokens. The canonical set
/// is (extend additively as new tools / surfaces ship — never rename
/// without bumping `CAPABILITY_VERSION`):
///
/// - `input.pointer.click`, `input.pointer.click.left`,
///   `input.pointer.click.right`, `input.pointer.click.double`,
///   `input.pointer.drag`, `input.pointer.scroll`,
///   `input.pointer.move`, `input.pointer.button` (raw down/up)
/// - `input.scroll.coordinates` (the live scroll schema accepts numeric x/y;
///   does not imply focus-free background delivery)
/// - `input.keyboard.type`, `input.keyboard.hotkey`,
///   `input.keyboard.press`
/// - `input.delivery_mode` (the live tool schema accepts the shared
///   `background` / `foreground` delivery ladder)
/// - `screen.capture`, `screen.capture.window`,
///   `screen.capture.region`, `screen.dimensions`,
///   `screen.cursor.position`
/// - `accessibility.tree`, `accessibility.tree.structured`,
///   `accessibility.tree.bounded`, `accessibility.window_state`,
///   `accessibility.element_tokens` (Surface 6 — tool accepts the
///   opaque `element_token` arg)
/// - `app.launch`, `app.list`, `app.kill`, `window.list`,
///   `window.activate`, `window.frame.set`, `window.debug_info`
/// - `system.permissions.tcc`,
///   `system.permissions.tcc.accessibility`,
///   `system.permissions.tcc.screen_recording`
/// - `system.config.read`, `system.config.write`
/// - `session.lifecycle.start`, `session.lifecycle.read`,
///   `session.lifecycle.list`, `session.lifecycle.end`, plus the deprecated
///   `session.capture_scope`, `session.capture_scope.read`, and
///   `session.capture_scope.escalate` compatibility tokens
/// - `agent_cursor.move`, `agent_cursor.set_enabled`,
///   `agent_cursor.set_motion`, `agent_cursor.set_theme`,
///   `agent_cursor.set_badge`, `agent_cursor.state`
/// - `recording.start`, `recording.stop`, `recording.state`,
///   `recording.replay`, `recording.install_dependency`
/// - `page.action`
/// - `browser.state`, `browser.prepare`, `browser.navigate`,
///   `browser.motion.policy`,
///   `browser.input.click`, `browser.input.type`, `browser.input.files`,
///   `browser.dialog`
/// - `driver.update_check`, `driver.guide`, `driver.probe`
/// - `history.status`, `history.query`
///
/// Tools with no entry get `[]` — that's fine, it just means
/// downstream consumers fall back to matching by tool name for them.
pub fn default_capabilities_for(tool_name: &str) -> Vec<String> {
    if let Some(capabilities) = cua_driver_contract::tool_capabilities(tool_name) {
        return capabilities;
    }
    let caps: &[&str] = match tool_name {
        // ── input.pointer ────────────────────────────────────────────
        //
        // Surface 6: tools that accept the opaque `element_token` arg
        // claim the `accessibility.element_tokens` token so consumers can branch
        // on its presence — Hermes' wrapper currently does this by name
        // for each tool; the capability token removes that coupling.
        "double_click" => &[
            "input.pointer.click",
            "input.pointer.click.left",
            "input.pointer.click.double",
            "accessibility.element_tokens",
        ],
        "right_click" => &[
            "input.pointer.click",
            "input.pointer.click.right",
            "accessibility.element_tokens",
        ],
        "mouse_drag" => &["input.pointer.drag"],
        "parallel_mouse_drag" => &["input.pointer.drag"],
        "mouse_button_down" => &["input.pointer.button"],
        "mouse_button_up" => &["input.pointer.button"],
        // ── input.keyboard ───────────────────────────────────────────
        // `type_text` claims `terminal_safe` because every platform
        // implementation detects terminal-emulator targets (bundle id
        // on macOS, WM_CLASS / process name on Linux, window class on
        // Windows) and routes past the accessibility-text channel to
        // key-event synthesis — bypassing the silent-drop that
        // otherwise affects Ghostty / iTerm2 / Terminal.app / Windows
        // Terminal / mintty / GVim, etc. See the per-platform
        // `terminal` module for the matched list and the structured
        // `path: "ax" | "key_events"` field on the response.
        // `type_text_chars` is a deprecated alias resolved at invoke
        // time on macOS/Windows. On Linux it's still registered (see
        // platform-linux/impl_.rs). The Linux implementation runs
        // XSendEvent per-character without the terminal short-circuit,
        // so we deliberately do NOT claim `terminal_safe` here — the
        // contract is intentionally narrower than `type_text`'s. It
        // still accepts `element_token`, hence the tokens claim.
        "type_text_chars" => &["input.keyboard.type", "accessibility.element_tokens"],
        "set_value" => &[
            // Bulk-set an editable field's value — semantically a
            // typing surface, even though the implementation skips
            // per-key events.
            "input.keyboard.type",
            "accessibility.element_tokens",
        ],

        // ── screen / capture ─────────────────────────────────────────
        // Note: the regular `screenshot` tool was removed from the
        // surface in PR #1692 — get_window_state's vision capture mode
        // is the canonical screenshot path. `zoom` returns a JPEG of
        // a window region, so it claims screen.capture.region.
        "zoom" => &[
            "screen.capture",
            "screen.capture.window",
            "screen.capture.region",
        ],
        // ── accessibility / window state ─────────────────────────────
        "get_accessibility_tree" => &["accessibility.tree", "accessibility.tree.structured"],
        "get_window_state" => &[
            "accessibility.window_state",
            "accessibility.tree",
            "accessibility.tree.structured",
            "accessibility.tree.bounded",
            // Surface 6: emits `element_token` on every structured
            // element entry — paired with the existing integer
            // `element_index`.
            "accessibility.element_tokens",
            // capture_mode:"vision" returns a window screenshot — see
            // platform-{macos,windows,linux}/src/tools/get_window_state.rs.
            "screen.capture",
            "screen.capture.window",
        ],
        "parse_visual_regions" => &["screen.perception.visual_regions"],

        // ── apps / windows ───────────────────────────────────────────
        "launch_app" => &["app.launch"],
        "list_apps" => &["app.list"],
        "kill_app" => &["app.kill"],
        "agent_display" => &["display.virtual"],
        "list_windows" => &["window.list"],
        "bring_to_front" => &["window.activate"],
        "set_window_frame" => &["window.frame.set"],
        "debug_window_info" => &["window.debug_info"],

        // ── permissions / config ─────────────────────────────────────
        // The macOS TCC tokens are claimed even on Windows/Linux —
        // `check_permissions` on those platforms still reports the
        // same accessibility/screen_recording booleans (mapped to the
        // platform's own permission model), so the capability surface
        // stays platform-agnostic.
        "check_permissions" => &[
            "system.permissions.tcc",
            "system.permissions.tcc.accessibility",
            "system.permissions.tcc.screen_recording",
        ],
        "get_config" => &["system.config.read"],
        "set_config" => &["system.config.write"],

        // ── agent cursor ─────────────────────────────────────────────
        "set_agent_cursor_enabled" => &["agent_cursor.set_enabled"],
        "set_agent_cursor_motion" => &["agent_cursor.set_motion"],
        "set_agent_cursor_theme" => &["agent_cursor.set_theme"],
        "set_agent_cursor_badge" => &["agent_cursor.set_badge"],
        "get_agent_cursor_state" => &["agent_cursor.state"],

        // ── recording / replay ───────────────────────────────────────
        "start_recording" => &["recording.start"],
        "stop_recording" => &["recording.stop"],
        "get_recording_state" => &["recording.state"],
        "replay_trajectory" => &["recording.replay"],
        "run_steps" => &["input.batch"],
        "run_script" => &["input.script"],
        "install_ffmpeg" => &["recording.install_dependency"],
        "install_extension" => &["extension.install"],

        // ── cross-platform page ──────────────────────────────────────
        "page" => &["page.action"],

        // ── browser-tool v1 (exact-or-refused CDP surface) ───────────
        // Additive tokens; see `crate::browser` for semantics. The
        // input tools claim distinct browser.* tokens (not the
        // input.pointer/keyboard families) because they act inside a
        // page via CDP, not on the OS input layer.
        "get_browser_state" => &["browser.state"],
        "browser_prepare" => &["browser.prepare"],
        "browser_navigate" => &["browser.navigate"],
        "browser_motion_policy" => &["browser.motion.policy"],
        "browser_click" => &["browser.input.click"],
        "browser_type" => &["browser.input.type"],
        "browser_select" => &["browser.input.select"],
        "browser_dialog" => &["browser.dialog"],
        "browser_set_input_files" => &["browser.input.files"],
        "browser_download" => &["browser.download"],
        "browser_pointer" => &["browser.input.pointer"],

        // ── driver self-service ──────────────────────────────────────
        "check_for_update" => &["driver.update_check"],
        "get_guide" => &["driver.guide"],
        "probe" => &["driver.probe"],

        // ── encrypted local Computer History ─────────────────────────
        "history_status" => &["history.status"],
        "history_query" => &["history.query"],

        // ── unsupported_platform stub & anything else ────────────────
        _ => &[],
    };
    caps.iter().map(|s| (*s).to_owned()).collect()
}

/// Capabilities advertised by a concrete runtime tool definition.
///
/// Most capabilities are stable properties of a tool name and come from the
/// typed portable contract (or the legacy runtime-only map). Delivery mode and
/// scroll coordinates are derived from the live schema. The typed desktop SDK
/// exposes a narrower, desktop-only input while the live schemas additionally accept
/// window-targeted `delivery_mode`. Deriving these tokens from the concrete
/// schema keeps `tools/list` truthful on every platform and prevents either
/// overclaiming a tool that cannot accept the field or omitting support from a
/// richer live schema.
pub fn advertised_capabilities_for(tool_name: &str, input_schema: &Value) -> Vec<String> {
    let mut capabilities = default_capabilities_for(tool_name);
    let accepts_delivery_mode = schema_accepts_delivery_mode(input_schema);
    if accepts_delivery_mode
        && !capabilities
            .iter()
            .any(|capability| capability == "input.delivery_mode")
    {
        capabilities.push("input.delivery_mode".into());
    }
    if tool_name == "scroll"
        && ["x", "y"].iter().all(|field| {
            matches!(
                input_schema["properties"][field]["type"].as_str(),
                Some("number" | "integer")
            )
        })
    {
        capabilities.push("input.scroll.coordinates".into());
    }
    capabilities
}

fn schema_accepts_delivery_mode(input_schema: &Value) -> bool {
    input_schema
        .pointer("/properties/delivery_mode")
        .is_some_and(Value::is_object)
}

/// Canonicalize the hidden pre-0.7 Windows `dispatch` compatibility alias.
///
/// This runs at the native dispatch boundary before policy, protected-resource
/// authorization, recording, and platform execution. Every downstream
/// consumer therefore sees the same modern field and one of the two supported
/// values. The live schema remains modern-only, and schema gating prevents an
/// unrelated tool's `dispatch` argument from being reinterpreted.
///
/// Presence of `delivery_mode` always wins, including when its value is null or
/// malformed. As with the platform parsers, only an explicit case-insensitive
/// `foreground` opts into foreground delivery; every other supplied value,
/// including the removed legacy `auto`, fails closed to `background`.
fn normalize_delivery_mode_args(tool: &ToolDef, args: &mut Value) {
    if !schema_accepts_delivery_mode(&tool.input_schema) {
        return;
    }
    let Some(arguments) = args.as_object_mut() else {
        return;
    };

    let supplied = if arguments.contains_key("delivery_mode") {
        arguments.get("delivery_mode")
    } else {
        arguments.get("dispatch")
    };
    let Some(supplied) = supplied else {
        return;
    };
    let mode = if supplied
        .as_str()
        .is_some_and(|value| value.eq_ignore_ascii_case("foreground"))
    {
        "foreground"
    } else {
        "background"
    };

    arguments.remove("dispatch");
    arguments.insert("delivery_mode".to_owned(), Value::String(mode.to_owned()));
}

/// Runtime-owned provenance for protected-resource admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtectedResourceOwnership {
    UserOwned,
    DriverOwned,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtectedResourceScopeError {
    pub code: Option<&'static str>,
    pub message: String,
}

impl From<String> for ProtectedResourceScopeError {
    fn from(message: String) -> Self {
        Self {
            code: None,
            message,
        }
    }
}

impl From<&str> for ProtectedResourceScopeError {
    fn from(message: &str) -> Self {
        Self::from(message.to_owned())
    }
}

impl From<crate::browser::BrowserRefusal> for ProtectedResourceScopeError {
    fn from(refusal: crate::browser::BrowserRefusal) -> Self {
        Self {
            code: Some(refusal.code.as_str()),
            message: refusal.message,
        }
    }
}

impl std::fmt::Display for ProtectedResourceScopeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// A callable tool handler. Object-safe — uses `Box<dyn Tool>`.
#[async_trait]
pub trait Tool: Send + Sync {
    fn def(&self) -> &ToolDef;

    /// Implementation-attested routing that cannot touch the primary input
    /// lane. The adapter must serialize its own lifecycle and fail closed if
    /// that independent route is unavailable; it must never fall back to
    /// global input. Caller fields alone cannot establish this guarantee.
    /// Existing platform routes conservatively retain global coordination.
    fn has_independent_input_lane(&self, _args: &Value) -> bool {
        false
    }

    /// Trusted implementation-side provenance for prompt-light disposable
    /// resources. The default is deliberately conservative: caller arguments
    /// never establish ownership, and an adapter may skip protected consent
    /// only when the concrete tool can prove it from runtime-owned state.
    async fn protected_resource_ownership(
        &self,
        _adapter_id: &str,
        _args: &Value,
    ) -> ProtectedResourceOwnership {
        ProtectedResourceOwnership::UserOwned
    }

    /// Return implementation-attested identity for an exact protected
    /// resource. Callers cannot supply this value directly. Adapters that
    /// require process or browser identity fail closed when the concrete tool
    /// cannot produce it.
    async fn protected_resource_scope(
        &self,
        _adapter_id: &str,
        _args: &Value,
    ) -> Result<Option<Value>, ProtectedResourceScopeError> {
        Ok(None)
    }

    /// Re-prove a protected scope immediately before a destructive dispatch.
    /// The default is conservative equality against a fresh attestation.
    async fn validate_protected_resource_scope(
        &self,
        adapter_id: &str,
        args: &Value,
        approved_scope: &Value,
    ) -> Result<(), ProtectedResourceScopeError> {
        match self.protected_resource_scope(adapter_id, args).await? {
            Some(current) if current == *approved_scope => Ok(()),
            Some(_) => Err("the protected resource identity changed before dispatch".into()),
            None => Err("the protected resource identity cannot be re-proven".into()),
        }
    }

    async fn invoke(&self, args: Value) -> ToolResult;
}

struct RuntimeCleanup(Option<Box<dyn FnOnce() + Send + Sync>>);

impl Drop for RuntimeCleanup {
    fn drop(&mut self) {
        if let Some(cleanup) = self.0.take() {
            cleanup();
        }
    }
}

/// Transport evidence admitted only through a trusted protocol adapter.
///
/// The values are extracted from the adapter's private argument envelope and
/// then removed before the canonical authorization boundary evaluates caller
/// input. Keeping the evidence separate lets the registry reject forged
/// underscore-prefixed fields without discarding facts proved by the host
/// transport.
#[derive(Clone, Debug, Default)]
pub struct TrustedInvocationEvidence {
    session_id: Option<String>,
    transport_session_id: Option<String>,
    browser_download_mcp_host_approved: bool,
    /// Who originated the input (`_input_origin`): a trusted host relaying
    /// a human's input marks it so no agent cursor is drawn for it.
    input_origin: Option<crate::agent_cursor::InputOrigin>,
    /// Window-relative pixels are native window pixels (see
    /// [`ToolRegistry::invoke_with_native_window_pixels`]). Never read from
    /// arguments: only that in-process entry point sets it.
    native_window_pixels: bool,
}

impl TrustedInvocationEvidence {
    #[doc(hidden)]
    pub fn extract_from_adapter_args(args: &mut Value) -> Self {
        let mut evidence = Self::default();
        if let Some(arguments) = args.as_object_mut() {
            evidence.session_id = arguments
                .remove("_session_id")
                .and_then(|value| value.as_str().map(str::to_owned))
                .filter(|value| !value.is_empty());
            evidence.transport_session_id = arguments
                .remove("_transport_session_id")
                .and_then(|value| value.as_str().map(str::to_owned))
                .filter(|value| !value.is_empty());
            evidence.browser_download_mcp_host_approved = arguments
                .remove(crate::browser::download::MCP_HOST_DOWNLOAD_APPROVAL_ARG)
                .and_then(|value| value.as_bool())
                == Some(true);
            evidence.input_origin = arguments
                .remove(crate::agent_cursor::INPUT_ORIGIN_ARG)
                .and_then(|value| {
                    value
                        .as_str()
                        .and_then(crate::agent_cursor::InputOrigin::parse)
                });
        }
        crate::tool_args::sanitize_reserved_args(args);
        evidence
    }

    /// Record the call's input origin for the cursor key it resolves to
    /// (`session`, else `_session_id`, else `cursor_id`, after namespacing),
    /// so every platform overlay and the cursor hook embedder see it.
    fn record_input_origin(&self, args: &Value) {
        let Some(origin) = self.input_origin else {
            return;
        };
        if let Some(key) = ["session", "_session_id", "cursor_id"]
            .into_iter()
            .find_map(|key| {
                args.get(key)
                    .and_then(Value::as_str)
                    .filter(|v| !v.is_empty())
            })
        {
            crate::agent_cursor::set_input_origin(key, origin);
        }
    }

    /// The call's identity, from this evidence and the trusted context. The
    /// arguments contribute only their public `session` label.
    fn dispatch_identity(
        &self,
        tool_name: &str,
        public_args: &Value,
        context: &crate::session_authorization::EffectiveAuthorizationContext,
    ) -> DispatchIdentity {
        DispatchIdentity::resolve(
            RuntimeScope::new(context.runtime_scope_key()),
            self.session_id.as_deref(),
            self.transport_session_id
                .as_deref()
                .or(context.transport_session()),
            public_args,
            session_selecting_tool(tool_name),
        )
    }

    fn apply_runtime_args(&self, args: &mut Value) {
        let Some(arguments) = args.as_object_mut() else {
            return;
        };
        if self.browser_download_mcp_host_approved {
            arguments.insert(
                crate::browser::download::MCP_HOST_DOWNLOAD_APPROVAL_ARG.to_owned(),
                Value::Bool(true),
            );
        }
        if self.native_window_pixels {
            arguments.insert(
                crate::snapshot_store::NATIVE_WINDOW_PIXELS_ARG.to_owned(),
                Value::Bool(true),
            );
        }
    }
}

/// Thread-safe collection of all registered tools.
pub struct ToolRegistry {
    action_cursor: crate::window_observation::ActionCursor,
    tools: HashMap<String, Box<dyn Tool>>,
    /// Ordered list of tool names for `tools/list`.
    order: Vec<String>,
    /// Shared recording session — auto-records each non-read-only tool call.
    pub recording: Arc<RecordingSession>,
    /// Optional encrypted Computer History runtime. It is installed only by a
    /// trusted host that admitted the experimental preview.
    history: Option<Arc<crate::history::HistoryManager>>,
    replay_registry: ReplayRegistrySlot,
    session_end_hooks: Vec<crate::session::SessionEndHookRegistration>,
    session_revive_hooks: Vec<crate::session::SessionReviveHookRegistration>,
    cursor_outcome_readers: Vec<crate::session::CursorOutcomeReaderRegistration>,
    _recording_state_readers: Vec<crate::session::RecordingStateReaderRegistration>,
    runtime_cleanups: Vec<RuntimeCleanup>,
    capture_service: Arc<crate::capture_runtime::CaptureService>,
    /// Fast-path read-time state, owned by this runtime and cleared per
    /// session when that session ends.
    guard_store: Arc<crate::fast_path::store::GuardStore>,
    /// Runtime-owned protected-consent broker shared by every resource
    /// adapter. Keeping it at the canonical dispatch boundary prevents
    /// browser, desktop, and file adapters from growing independent provider
    /// identities or grant lifecycles.
    approval_broker: Arc<crate::consent::ApprovalBroker>,
    protected_resource_grants: Arc<crate::consent::ProtectedResourceGrants>,
    protected_resource_ownership: Arc<crate::consent::ProtectedResourceOwnershipStore>,
    /// How a batch learns which window an `element_token` belongs to; set by
    /// the platform that owns the snapshot store.
    token_window_resolver: Option<TokenWindowResolver>,
    /// How a capability-manifest check learns which process a window really
    /// belongs to; set by a platform whose windows can be hosted by another
    /// process.
    window_identity_resolver: Option<WindowIdentityResolver>,
    /// What `list_apps` said about each running process instance a
    /// capability-manifest check looked at, so that check does not list every
    /// installed app again on each call.
    app_identities: Arc<Mutex<HashMap<AppIdentityKey, AppIdentity>>>,
}

/// One process instance: its pid, its OS start time and its executable, as the
/// platform attested them. A reused pid has another start time, so it is
/// another key and is listed again.
type AppIdentityKey = (i64, u64, Option<String>);

/// The fields `list_apps` gave one process instance, and when.
#[derive(Clone)]
struct AppIdentity {
    fields: Vec<(&'static str, Value)>,
    at: std::time::Instant,
    /// Since when `list_apps` has not named this instance; `None` once it has.
    unnamed_since: Option<std::time::Instant>,
}

impl AppIdentity {
    /// A named instance is reusable at once. An unnamed one may still be
    /// starting, so it is listed again until it has stayed unnamed for
    /// [`APP_UNNAMED_SETTLE`]; then it is reused too, so a process `list_apps`
    /// never names (a Windows Store app's own process) stops paying a full
    /// listing on each call.
    fn settled(&self) -> bool {
        self.unnamed_since
            .is_none_or(|since| since.elapsed() >= APP_UNNAMED_SETTLE)
    }
}

/// How long one process instance's `list_apps` answer is reused. A process
/// keeps its identity while it runs; the bound only limits how long an app
/// installed or removed meanwhile goes unnoticed.
const APP_IDENTITY_TTL: Duration = Duration::from_secs(60);

/// How long a process instance must stay unnamed by `list_apps` before that
/// answer is reused. A Windows listing takes longer than this, so in practice
/// an unnamed process is listed twice there, then remembered.
const APP_UNNAMED_SETTLE: Duration = Duration::from_millis(250);

/// Call arguments (carrying an `element_token`) -> the `(pid, window_id)` of
/// the live snapshot that token names, or `None` when it is stale or unknown.
pub type TokenWindowResolver = Arc<dyn Fn(&Value) -> Option<(i32, u64)> + Send + Sync + 'static>;

/// The `(pid, window_id)` of a window -> the pid of the app it hosts, when the
/// owning process is a shared host rather than the app (a Windows packaged
/// app's frame is owned by `ApplicationFrameHost.exe`). `None` keeps the
/// owning pid as the window's identity.
pub type WindowIdentityResolver = Arc<dyn Fn(i64, u64) -> Option<i64> + Send + Sync + 'static>;

impl ToolRegistry {
    pub fn new() -> Self {
        Self::new_with_protected_consent_provider(None)
    }

    /// Construct a registry with a provider installed by a trusted embedding
    /// host. Public tool calls and transport metadata cannot replace it.
    pub fn new_with_protected_consent_provider(
        provider: Option<Arc<dyn crate::consent::ProtectedConsentProvider>>,
    ) -> Self {
        let capture_service = Arc::new(crate::capture_runtime::CaptureService::default());
        let approval_broker = Arc::new(crate::consent::ApprovalBroker::new(provider));
        let protected_resource_grants = Arc::new(crate::consent::ProtectedResourceGrants::new(
            approval_broker.clone(),
        ));
        let protected_resource_ownership =
            Arc::new(crate::consent::ProtectedResourceOwnershipStore::default());
        let weak_grants = Arc::downgrade(&protected_resource_grants);
        let weak_ownership = Arc::downgrade(&protected_resource_ownership);
        let weak_captures = Arc::downgrade(&capture_service);
        let guard_store = Arc::new(crate::fast_path::store::GuardStore::new());
        let weak_guard_store = Arc::downgrade(&guard_store);
        let session_end_hook =
            crate::session::register_scoped_session_end_hook(move |session_id| {
                crate::agent_cursor::forget_input_origin(session_id);
                // An idle sweep only pauses a session: the same label can be
                // started again and still owns what it launched. A later
                // terminal end reruns this hook and drops it.
                if let Some(ownership) = weak_ownership.upgrade().filter(|_| {
                    crate::session::session_end_reason(session_id)
                        != Some(crate::session::SessionEndReason::IdleTimeout)
                }) {
                    ownership.remove_session(session_id);
                }
                if let Some(captures) = weak_captures.upgrade() {
                    captures.retire_session_id(session_id);
                }
                if let Some(guard_store) = weak_guard_store.upgrade() {
                    guard_store.retire_session(session_id);
                }
                let Some(grants) = weak_grants.upgrade() else {
                    return;
                };
                let revoked = grants.revoke_session(session_id);
                if revoked.is_empty() {
                    return;
                }
                if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                    runtime.spawn(async move {
                        for grant in revoked {
                            grants.broker().revoke(&grant).await;
                        }
                    });
                }
            });
        let recording = Arc::new(RecordingSession::new());
        let weak_recording = Arc::downgrade(&recording);
        let recording_state_reader =
            crate::session::register_scoped_recording_state_reader(Arc::new(move |session_id| {
                weak_recording.upgrade().is_some_and(|recording| {
                    let state = recording.current_state();
                    state.enabled && state.owner.as_deref() == Some(session_id)
                })
            }));
        Self {
            tools: HashMap::new(),
            order: Vec::new(),
            recording,
            history: None,
            replay_registry: Arc::new(std::sync::Mutex::new(std::sync::Weak::new())),
            session_end_hooks: vec![session_end_hook],
            session_revive_hooks: Vec::new(),
            cursor_outcome_readers: Vec::new(),
            _recording_state_readers: vec![recording_state_reader],
            runtime_cleanups: Vec::new(),
            capture_service,
            guard_store,
            approval_broker,
            protected_resource_grants,
            protected_resource_ownership,
            token_window_resolver: None,
            window_identity_resolver: None,
            app_identities: Arc::new(Mutex::new(HashMap::new())),
            action_cursor: Default::default(),
        }
    }

    /// Install the resolver that maps an `element_token` to its snapshot's
    /// window, so `run_steps` can take the window to observe from a token.
    pub fn set_token_window_resolver(&mut self, resolver: TokenWindowResolver) {
        self.token_window_resolver = Some(resolver);
    }

    /// Install the resolver that maps a hosted window to the app it hosts, so
    /// a manifest app grant matches the app rather than its shared host.
    pub fn set_window_identity_resolver(&mut self, resolver: WindowIdentityResolver) {
        self.window_identity_resolver = Some(resolver);
    }

    /// The `(pid, window_id)` a live `element_token` in `args` names.
    pub fn window_for_token(&self, args: &Value) -> Option<(i32, u64)> {
        (self.token_window_resolver.as_ref()?)(args)
    }

    /// Return the runtime-owned broker for adapter construction.
    ///
    /// This is intentionally not exposed through MCP/CLI arguments. Platform
    /// registries pass the clone to resource adapters while assembling one
    /// trusted runtime.
    pub fn approval_broker(&self) -> Arc<crate::consent::ApprovalBroker> {
        self.approval_broker.clone()
    }

    /// Return the immutable-capture service owned by this runtime registry.
    pub fn capture_service(&self) -> Arc<crate::capture_runtime::CaptureService> {
        self.capture_service.clone()
    }

    /// Return the fast-path guard store owned by this runtime registry.
    pub fn guard_store(&self) -> Arc<crate::fast_path::store::GuardStore> {
        self.guard_store.clone()
    }

    pub fn protected_resource_grants(&self) -> Arc<crate::consent::ProtectedResourceGrants> {
        self.protected_resource_grants.clone()
    }

    pub fn protected_resource_ownership(
        &self,
    ) -> Arc<crate::consent::ProtectedResourceOwnershipStore> {
        self.protected_resource_ownership.clone()
    }

    async fn snapshot_running_pids(&self) -> Option<std::collections::BTreeSet<i64>> {
        let tool = self.tools.get("list_apps")?;
        let result = tool.invoke(serde_json::json!({})).await;
        if result.is_error == Some(true) {
            return None;
        }
        let apps = result.structured_content?.get("apps")?.as_array()?.clone();
        Some(
            apps.into_iter()
                .filter_map(|app| app.get("pid").and_then(Value::as_i64))
                .filter(|pid| *pid > 0)
                .collect(),
        )
    }

    async fn attest_process_fingerprint(
        &self,
        pid: i64,
    ) -> Option<crate::browser::ProcessFingerprint> {
        let tool = self.tools.get("kill_app")?;
        let scope = tool
            .protected_resource_scope("process_control", &serde_json::json!({"pid": pid}))
            .await
            .ok()??;
        serde_json::from_value(scope.get("fingerprint")?.clone()).ok()
    }

    /// Narrow an unscoped `list_windows` or `list_apps` result to the entries
    /// the capability manifest authorizes one by one, using the same window
    /// and application identity checks a pid-scoped observation passes.
    /// Nothing about a refused entry survives: the text is rebuilt from the
    /// kept records, and window stacking is renumbered without gaps.
    async fn filter_listing_to_manifest(
        &self,
        tool_name: &str,
        manifest: &crate::session_manifest::SessionManifest,
        result: &mut ToolResult,
    ) {
        let Some(mut structured) = result.structured_content.take() else {
            *result = ToolResult::error(format!(
                "{tool_name} returned no structured listing to narrow to the capability manifest"
            ));
            return;
        };
        let listing_key = if tool_name == "list_apps" {
            "apps"
        } else {
            "windows"
        };
        let Some(entries) = structured
            .get_mut(listing_key)
            .and_then(Value::as_array_mut)
            .map(std::mem::take)
        else {
            *result = ToolResult::error(format!(
                "{tool_name} returned no {listing_key} to narrow to the capability manifest"
            ));
            return;
        };
        // One `list_apps` read supplies every pid's claimed identity.
        let apps = if tool_name == "list_apps" {
            entries.clone()
        } else {
            match self.tools.get("list_apps") {
                Some(tool) => tool
                    .invoke(serde_json::json!({}))
                    .await
                    .structured_content
                    .and_then(|value| value.get("apps").cloned())
                    .and_then(|apps| match apps {
                        Value::Array(apps) => Some(apps),
                        _ => None,
                    })
                    .unwrap_or_default(),
                None => Vec::new(),
            }
        };
        let mut fingerprints: HashMap<i64, Option<Value>> = HashMap::new();
        let mut kept = Vec::new();
        for entry in entries {
            let Some(pid) = entry.get("pid").and_then(Value::as_i64) else {
                continue;
            };
            let (mut resource, identity_pid) = if tool_name == "list_apps" {
                (serde_json::json!({"kind": "application", "pid": pid}), pid)
            } else {
                let Some(window_id) = entry.get("window_id").and_then(Value::as_u64) else {
                    continue;
                };
                let identity_pid = self
                    .window_identity_resolver
                    .as_ref()
                    .and_then(|resolve| resolve(pid, window_id))
                    .unwrap_or(pid);
                (
                    serde_json::json!({"kind": "window", "pid": pid, "window_id": window_id}),
                    identity_pid,
                )
            };
            if identity_pid > 0 {
                let fingerprint = match fingerprints.get(&identity_pid) {
                    Some(fingerprint) => fingerprint.clone(),
                    None => {
                        let fingerprint = self
                            .attest_process_fingerprint(identity_pid)
                            .await
                            .and_then(|fingerprint| serde_json::to_value(fingerprint).ok());
                        fingerprints.insert(identity_pid, fingerprint.clone());
                        fingerprint
                    }
                };
                if let Some(fingerprint) = fingerprint {
                    resource["fingerprint"] = fingerprint;
                }
            }
            // An installed app that is not running has no pid to look up, so
            // its own record carries its claimed identity.
            let app = if tool_name == "list_apps" {
                Some(&entry)
            } else {
                apps.iter()
                    .find(|app| app.get("pid").and_then(Value::as_i64) == Some(identity_pid))
            };
            if let Some(app) = app {
                for key in ["bundle_id", "launch_path"] {
                    if let Some(value) = app.get(key).filter(|value| !value.is_null()) {
                        resource[key] = value.clone();
                    }
                }
            }
            if manifest
                .authorize_protected_resource("private_observation", &resource)
                .is_err()
            {
                continue;
            }
            let mut entry = entry;
            // A platform that nests an app's windows in its record lists only
            // the windows the manifest authorizes for that app.
            if let Some(windows) = entry.get_mut("windows").and_then(Value::as_array_mut) {
                windows.retain(|window| {
                    let mut resource = resource.clone();
                    resource["kind"] = Value::from("window");
                    resource["pid"] = window.get("pid").cloned().unwrap_or(Value::Null);
                    resource["window_id"] = window.get("window_id").cloned().unwrap_or(Value::Null);
                    manifest
                        .authorize_protected_resource("private_observation", &resource)
                        .is_ok()
                });
                renumber_z_indices(windows);
            }
            kept.push(entry);
        }
        // Only known keys survive, each rebuilt from the kept records, so a
        // platform's legacy alias or new field cannot carry a refused entry.
        let mut narrowed = serde_json::Map::new();
        let text = if tool_name == "list_apps" {
            narrowed.insert(
                "processes".to_owned(),
                Value::Array(
                    kept.iter()
                        .filter(|app| app.get("running").and_then(Value::as_bool) == Some(true))
                        .map(|app| {
                            serde_json::json!({
                                "pid": app.get("pid").cloned().unwrap_or(Value::Null),
                                "name": app.get("name").cloned().unwrap_or(Value::Null),
                            })
                        })
                        .collect(),
                ),
            );
            filtered_app_list_text(&kept)
        } else {
            renumber_z_indices(&mut kept);
            if let Some(legacy) = structured
                .get_mut("_legacy_windows")
                .and_then(Value::as_array_mut)
            {
                let ids: HashSet<(Option<i64>, Option<u64>)> = kept
                    .iter()
                    .map(|window| {
                        (
                            window.get("pid").and_then(Value::as_i64),
                            window.get("window_id").and_then(Value::as_u64),
                        )
                    })
                    .collect();
                legacy.retain(|window| {
                    ids.contains(&(
                        window.get("pid").and_then(Value::as_i64),
                        window.get("window_id").and_then(Value::as_u64),
                    ))
                });
                narrowed.insert(
                    "_legacy_windows".to_owned(),
                    Value::Array(std::mem::take(legacy)),
                );
            }
            if let Some(space) = structured.get("current_space_id") {
                narrowed.insert("current_space_id".to_owned(), space.clone());
            }
            filtered_window_list_text(&kept)
        };
        narrowed.insert(listing_key.to_owned(), Value::Array(kept));
        narrowed.insert("filtered_by_manifest".to_owned(), Value::Bool(true));
        result.content = vec![Content::text(text)];
        result.structured_content = Some(Value::Object(narrowed));
    }

    async fn enrich_application_resource(&self, resource: &mut Value, pid: i64) {
        let pid = resource
            .get("window_id")
            .and_then(Value::as_u64)
            .zip(self.window_identity_resolver.as_ref())
            .and_then(|(window_id, resolve)| resolve(pid, window_id))
            .unwrap_or(pid);
        let fingerprint = self.attest_process_fingerprint(pid).await;
        // Only an instance the platform pinned down (same pid, same start
        // time) may reuse an earlier answer; anything less is listed afresh.
        let key = fingerprint.as_ref().and_then(|fingerprint| {
            (fingerprint.pid == pid)
                .then_some(fingerprint.start_time)
                .flatten()
                .map(|start| (pid, start, fingerprint.executable.clone()))
        });
        if let Some(fingerprint) = fingerprint {
            resource["fingerprint"] = serde_json::to_value(fingerprint).unwrap_or(Value::Null);
        }
        let remembered = key
            .as_ref()
            .and_then(|key| self.app_identities.lock().ok()?.get(key).cloned())
            .filter(|identity| identity.at.elapsed() < APP_IDENTITY_TTL);
        let identity = match remembered {
            Some(identity) if identity.settled() => identity,
            remembered => {
                let Some(mut identity) = self.list_app_identity(pid).await else {
                    return;
                };
                if identity.fields.is_empty() {
                    identity.unnamed_since = Some(
                        remembered
                            .and_then(|remembered| remembered.unnamed_since)
                            .unwrap_or(identity.at),
                    );
                }
                if let (Some(key), Ok(mut identities)) = (key, self.app_identities.lock()) {
                    identities.retain(|_, identity| identity.at.elapsed() < APP_IDENTITY_TTL);
                    identities.insert(key, identity.clone());
                }
                identity
            }
        };
        for (key, value) in identity.fields {
            resource[key] = value;
        }
    }

    /// What `list_apps` says about `pid` now; `None` when it cannot be read
    /// (nothing is remembered then, so the next check asks again).
    async fn list_app_identity(&self, pid: i64) -> Option<AppIdentity> {
        let tool = self.tools.get("list_apps")?;
        let result = tool.invoke(serde_json::json!({})).await;
        if result.is_error == Some(true) {
            return None;
        }
        let apps = result
            .structured_content
            .as_ref()?
            .get("apps")?
            .as_array()?;
        let app = apps
            .iter()
            .find(|app| app.get("pid").and_then(Value::as_i64) == Some(pid));
        let fields = ["bundle_id", "launch_path"]
            .into_iter()
            .filter_map(|key| {
                app?.get(key)
                    .filter(|value| !value.is_null())
                    .map(|value| (key, value.clone()))
            })
            .collect();
        Some(AppIdentity {
            fields,
            at: std::time::Instant::now(),
            unnamed_since: None,
        })
    }

    /// Content-free authorization status for this exact runtime.
    pub fn authorization_status_json(&self) -> Value {
        crate::authorization::status_json_with_provider(self.approval_broker.provider_id())
    }

    pub fn register(&mut self, tool: Box<dyn Tool>) {
        let name = tool.def().name.clone();
        self.order.push(name.clone());
        self.tools.insert(name, tool);
    }

    pub fn is_known_tool(&self, name: &str) -> bool {
        name == "type_text_chars" || self.tools.contains_key(renamed_tool(name).unwrap_or(name))
    }

    pub fn retain_session_end_hook(
        &mut self,
        registration: crate::session::SessionEndHookRegistration,
    ) {
        self.session_end_hooks.push(registration);
    }

    pub fn retain_session_revive_hook(
        &mut self,
        registration: crate::session::SessionReviveHookRegistration,
    ) {
        self.session_revive_hooks.push(registration);
    }

    pub fn retain_cursor_outcome_reader(
        &mut self,
        registration: crate::session::CursorOutcomeReaderRegistration,
    ) {
        self.cursor_outcome_readers.push(registration);
    }

    pub fn retain_runtime_cleanup(&mut self, cleanup: impl FnOnce() + Send + Sync + 'static) {
        self.runtime_cleanups
            .push(RuntimeCleanup(Some(Box::new(cleanup))));
    }

    /// Register the four platform-independent recording/replay tools.
    /// Call this after all platform tools have been registered.
    pub fn register_recording_tools(&mut self) {
        let session = self.recording.clone();
        self.register(Box::new(StartRecordingTool::new(session.clone())));
        self.register(Box::new(StopRecordingTool::new(session.clone())));
        self.register(Box::new(GetRecordingStateTool::new(session)));
        self.register(Box::new(ReplayTrajectoryTool::new(
            self.replay_registry.clone(),
        )));
        self.register(Box::new(crate::recording_tools::InstallFfmpegTool));
    }

    /// Install the encrypted history hook and its two permission-gated,
    /// read-only agent tools. Lifecycle mutation remains daemon-private.
    pub fn register_history_tools(&mut self, manager: Arc<crate::history::HistoryManager>) {
        self.history = Some(manager.clone());
        self.register(Box::new(crate::history::HistoryStatusTool::new(
            manager.clone(),
        )));
        self.register(Box::new(crate::history::HistoryQueryTool::new(manager)));
    }

    pub fn history(&self) -> Option<Arc<crate::history::HistoryManager>> {
        self.history.clone()
    }

    /// Register the platform-independent lifecycle and compatibility tools
    /// (`start_session`, `get_session`, `list_sessions`, `end_session`, and
    /// the legacy capture-scope readers). Call alongside
    /// `register_recording_tools` from each platform's `register_all`.
    pub fn register_session_tools(&mut self) {
        use crate::session_tools::{
            EndSessionTool, GetSessionTool, ListSessionsTool, StartSessionTool,
        };
        self.register(Box::new(StartSessionTool));
        self.register(Box::new(GetSessionTool));
        self.register(Box::new(ListSessionsTool));
        self.register(Box::new(EndSessionTool));
        self.register(Box::new(crate::guide::GetGuideTool));
        self.register_batch_tools();
    }

    /// Register `run_steps`, which re-enters this registry for every step.
    /// Called from [`Self::register_session_tools`] so every platform that
    /// registers sessions gets it; [`Self::init_self_weak`] supplies the
    /// registry handle, as for `replay_trajectory`.
    fn register_batch_tools(&mut self) {
        self.register(Box::new(crate::batch_tools::RunStepsTool::new(
            self.replay_registry.clone(),
        )));
        // On by default; the operator can turn it off (see script_tool).
        #[cfg(feature = "script")]
        match crate::script_tool::disabled_by() {
            None => self.register_script_tool(),
            Some(setting) => tracing::debug!("run_script not offered: turned off by {setting}"),
        }
        #[cfg(not(feature = "script"))]
        tracing::debug!("run_script not offered: built without the `script` engine feature");
    }

    /// Register the `run_script` tool, which, like
    /// `run_steps`, re-enters this registry for every driver call.
    #[cfg(feature = "script")]
    pub fn register_script_tool(&mut self) {
        self.register(Box::new(crate::script_tool::RunScriptTool::new(
            self.replay_registry.clone(),
        )));
    }

    pub fn register_perception_tool(
        &mut self,
        client: impl Into<crate::perception_client::PerceptionClientHandle>,
    ) {
        let captures = self.capture_service();
        let resolve_binding = Arc::new(move |args: &Value| {
            captures.binding_from_args(args).map_err(|error| {
                crate::perception_client::error(
                    cua_driver_contract::VisualParseErrorCode::CaptureGenerationMismatch,
                    "capture session binding is unavailable",
                    false,
                    Some(error.to_string()),
                )
            })
        });
        self.register_perception_tool_with_binding_resolver(client, resolve_binding);
    }

    pub fn register_perception_tool_with_binding_resolver(
        &mut self,
        client: impl Into<crate::perception_client::PerceptionClientHandle>,
        resolve_binding: crate::perception_tools::CaptureBindingResolver,
    ) {
        crate::perception_tools::register_perception_tool(self, client, resolve_binding);
    }

    /// Wire up the replay tool's weak self-reference.
    /// Call this once, immediately after `Arc::new(registry)`.
    pub fn init_self_weak(self: &Arc<Self>) {
        *self.replay_registry.lock().unwrap() = Arc::downgrade(self);
    }

    /// Registered tools whose advertised input schema cannot admit a valid
    /// call through the dispatch argument check. Open schemas bypass that
    /// check, so each must be named in `open`.
    pub fn input_conformance_violations(&self, open: &[&str]) -> Vec<String> {
        let mut violations = Vec::new();
        for name in &self.order {
            let def = self.tools[name].def();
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

    pub fn tools_list(&self) -> Value {
        let list: Vec<Value> = self
            .order
            .iter()
            .filter(|name| crate::policy::is_tool_listable(name))
            .filter_map(|name| self.tools.get(name))
            .map(|tool| tool.def().to_list_entry())
            .collect();
        // `capability_version` is the contract version for the
        // capability tokens claimed by each tool entry. Bumped on
        // BREAKING vocabulary changes only; additive changes (new
        // tokens, new tools, new claims) keep the version. See
        // `CAPABILITY_VERSION` for the policy.
        //
        // `schema_version` is the contract version for the rest of
        // the tools/list entry shape (name/description/inputSchema/
        // annotations/capabilities). Pinned at "1" today — bumped on
        // a BREAKING change to that shape, NOT when we add a new
        // optional field (those stay backward-compatible).
        //
        // Both fields are additive: existing consumers that read only
        // `tools` keep working unchanged.
        serde_json::json!({
            "tools": list,
            "capability_version": CAPABILITY_VERSION,
            "schema_version": TOOLS_LIST_SCHEMA_VERSION,
            "enforcement_adapters": crate::authorization::enforcement_adapter_inventory_json(),
        })
    }

    /// Iterate over (name, &ToolDef) in registration order.
    pub fn iter_defs(&self) -> impl Iterator<Item = (&str, &ToolDef)> {
        self.order
            .iter()
            .filter_map(move |n| self.tools.get(n).map(|t| (n.as_str(), t.def())))
    }

    /// Get a tool's ToolDef by name, or None if unknown.
    pub fn get_def(&self, name: &str) -> Option<&ToolDef> {
        self.tools.get(name).map(|t| t.def())
    }

    #[cfg(test)]
    pub(crate) fn registered_tool(&self, name: &str) -> Option<&dyn Tool> {
        self.tools.get(name).map(|tool| tool.as_ref())
    }

    /// List all tool names in registration order.
    pub fn tool_names(&self) -> impl Iterator<Item = &str> {
        self.order.iter().map(|s| s.as_str())
    }

    /// Invoke a tool by name and (if recording is enabled) write its result to disk.
    pub async fn invoke(&self, name: &str, args: Value) -> ToolResult {
        self.invoke_in_process(name, args, false).await
    }

    /// Invoke for a trusted in-process host whose window-relative pixel
    /// arguments (`x`/`y`, `from_x`/`to_y`, ...) are native window pixels
    /// it measured itself, for example a Space stream relaying a viewer's
    /// input at the captured window's native geometry.
    ///
    /// Window-relative pixel actions otherwise need a current snapshot of
    /// that window with a screenshot owned by the calling session, which
    /// supplies the screenshot-to-native scale. This entry point uses scale
    /// 1.0 instead and needs no prior read. Element targets are unchanged:
    /// they still take an `element_token` from a current snapshot.
    ///
    /// It is a Rust API only. The marker it sets travels as trusted
    /// invocation evidence, never as a caller argument: dispatch strips every
    /// underscore-prefixed argument before evidence is applied, no protocol
    /// adapter extracts the marker, and nested registry calls (replay) do not
    /// inherit it. MCP, the CLI, the SDK ABI and the wire therefore cannot
    /// reach it.
    pub async fn invoke_with_native_window_pixels(&self, name: &str, args: Value) -> ToolResult {
        self.invoke_in_process(name, args, true).await
    }

    async fn invoke_in_process(
        &self,
        name: &str,
        args: Value,
        native_window_pixels: bool,
    ) -> ToolResult {
        if let Ok(context) = DISPATCH_AUTHORIZATION_CONTEXT.try_with(Arc::clone) {
            let mut args = args;
            let mut evidence = DISPATCH_TRUSTED_INVOCATION_EVIDENCE
                .try_with(Clone::clone)
                .unwrap_or_default();
            // Only the outermost in-process call vouches for its pixels.
            evidence.native_window_pixels = native_window_pixels;
            crate::tool_args::sanitize_reserved_args(&mut args);
            if let Some(bound_session) = context.public_session() {
                let Some(arguments) = args.as_object_mut() else {
                    return permission_denied_result(
                        "session-bound nested actions require an object argument".to_owned(),
                    );
                };
                if arguments
                    .get("session")
                    .and_then(Value::as_str)
                    .is_some_and(|session| session != bound_session)
                {
                    return permission_denied_result(
                        "nested action session does not match the bound authorization context"
                            .to_owned(),
                    );
                }
                arguments.insert(
                    "session".to_owned(),
                    Value::String(bound_session.to_owned()),
                );
            }
            return self
                .invoke_authorized(name, args, context.as_ref(), &evidence)
                .await;
        }
        let context = match crate::session_authorization::configured_registry()
            .and_then(|registry| registry.legacy_context())
        {
            Ok(context) => context,
            Err(error) => {
                return permission_denied_result(format!(
                    "authorization configuration is invalid: {error}"
                ))
            }
        };
        let evidence = TrustedInvocationEvidence {
            native_window_pixels,
            ..TrustedInvocationEvidence::default()
        };
        self.invoke_with_context_and_evidence(name, args, context, evidence)
            .await
    }

    /// Invoke from a protocol adapter that already stripped caller-owned
    /// reserved fields before adding its own transport evidence.
    #[doc(hidden)]
    pub async fn invoke_from_trusted_adapter(&self, name: &str, args: Value) -> ToolResult {
        self.invoke_from_trusted_adapter_in_process(name, args, false)
            .await
    }

    /// [`Self::invoke_from_trusted_adapter`] for an in-process host whose
    /// window-relative pixels are native window pixels; see
    /// [`Self::invoke_with_native_window_pixels`].
    #[doc(hidden)]
    pub async fn invoke_from_trusted_adapter_with_native_window_pixels(
        &self,
        name: &str,
        args: Value,
    ) -> ToolResult {
        self.invoke_from_trusted_adapter_in_process(name, args, true)
            .await
    }

    async fn invoke_from_trusted_adapter_in_process(
        &self,
        name: &str,
        mut args: Value,
        native_window_pixels: bool,
    ) -> ToolResult {
        let mut evidence = TrustedInvocationEvidence::extract_from_adapter_args(&mut args);
        evidence.native_window_pixels = native_window_pixels;
        let context = match crate::session_authorization::configured_registry()
            .and_then(|registry| registry.legacy_context())
        {
            Ok(context) => context,
            Err(error) => {
                return permission_denied_result(format!(
                    "authorization configuration is invalid: {error}"
                ))
            }
        };
        self.invoke_with_context_and_evidence(name, args, context, evidence)
            .await
    }

    /// Invoke through an immutable context chosen by the trusted runtime host.
    ///
    /// The task-local scope deliberately propagates the same authority through
    /// nested registry calls. Without this, replay or another composite tool
    /// could accidentally fall back to the process compatibility context.
    pub async fn invoke_with_context(
        &self,
        name: &str,
        args: Value,
        context: Arc<crate::session_authorization::EffectiveAuthorizationContext>,
    ) -> ToolResult {
        self.invoke_with_context_and_evidence(
            name,
            args,
            context,
            TrustedInvocationEvidence::default(),
        )
        .await
    }

    #[doc(hidden)]
    pub async fn invoke_with_context_and_evidence(
        &self,
        name: &str,
        args: Value,
        context: Arc<crate::session_authorization::EffectiveAuthorizationContext>,
        evidence: TrustedInvocationEvidence,
    ) -> ToolResult {
        let runtime_scope = context.runtime_scope_key();
        DISPATCH_RUNTIME_SCOPE
            .scope(runtime_scope, async {
                DISPATCH_TRUSTED_INVOCATION_EVIDENCE
                    .scope(evidence.clone(), async {
                        DISPATCH_AUTHORIZATION_CONTEXT
                            .scope(
                                context.clone(),
                                self.invoke_authorized(name, args, context.as_ref(), &evidence),
                            )
                            .await
                    })
                    .await
            })
            .await
    }

    /// The canonical native dispatch boundary. Every refusal and every
    /// unconfirmed action leaves it with a `hint` (and a `next_call` when one
    /// exists); see [`crate::recovery_hint`].
    async fn invoke_authorized(
        &self,
        name: &str,
        args: Value,
        context: &crate::session_authorization::EffectiveAuthorizationContext,
        evidence: &TrustedInvocationEvidence,
    ) -> ToolResult {
        // Before anything reads `window_id`: a decimal-string id becomes the
        // integer every reader below expects (#5617).
        let mut args = args;
        cua_driver_contract::window_id::normalize_window_id_args(&mut args);
        let seed = crate::recovery_hint::Seed::from_args(&args);
        let nudge_args = serde_json::json!({
            "pid": args.get("pid"),
            "window_id": args.get("window_id"),
        });
        let session = args
            .get("session")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let in_batch = crate::step_pacing::in_batch();
        let tool = match name {
            "type_text_chars" => "type_text",
            other => renamed_tool(other).unwrap_or(other),
        };
        let wait = crate::desktop_state::Dispatch::current().action_wait(tool, &args);
        let delta_target = (!in_batch && crate::fast_path::wire::returns_delta(tool))
            .then(|| crate::fast_path::wire::delta_target(&args, &self.guard_store))
            .flatten();
        // Nested SDK plans can reenter this path. Keep a single copy of
        // the registry future off the native executor's stack.
        let invoke = Box::pin(async {
            let result = match wait {
                Ok(wait) => {
                    crate::post_action_wait::scope(
                        wait,
                        self.invoke_authorized_unannotated(name, args, context, evidence),
                    )
                    .await
                }
                Err((message, structured)) => {
                    ToolResult::error(message).with_structured(structured)
                }
            };
            if result.is_error == Some(true) && is_physical_desktop_action(tool) {
                crate::desktop_state::Dispatch::current().action_failed();
            }
            result
        });
        let mut result =
            if is_physical_desktop_action(tool) || matches!(tool, "run_steps" | "run_script") {
                crate::desktop_state::request(invoke)
                    .await
                    .unwrap_or_else(|error| ToolResult::error(error.to_string()))
            } else {
                invoke.await
            };
        // Fast path `on` (CUA-3102): a direct action returns the window's
        // delta in the same result, so the agent needs no separate re-read.
        if let Some((pid, window_id)) = delta_target.filter(|_| result.is_error != Some(true)) {
            let mut read = serde_json::json!({
                "pid": pid,
                "window_id": window_id,
                "since": "latest",
            });
            if let Some(session) = session.as_deref() {
                read["session"] = Value::String(session.to_owned());
            }
            let delta =
                Box::pin(self.invoke_authorized("get_window_state", read, context, evidence)).await;
            crate::fast_path::wire::attach_delta(&mut result, delta);
        }
        crate::recovery_hint::annotate(tool, &seed, &mut result);
        crate::batch_nudge::annotate(tool, session.as_deref(), in_batch, &nudge_args, &mut result);
        result
    }

    async fn invoke_authorized_unannotated(
        &self,
        name: &str,
        mut args: Value,
        context: &crate::session_authorization::EffectiveAuthorizationContext,
        evidence: &TrustedInvocationEvidence,
    ) -> ToolResult {
        // This function is the canonical native dispatch boundary. Keep
        // transport-side stripping as defense in depth, but never trust a
        // future same-process embedder to remember it: underscore-prefixed
        // fields carry registry-internal attestations and must not be
        // caller-forgeable here.
        crate::tool_args::sanitize_reserved_args(&mut args);
        let original_name = name;

        if crate::session::is_runtime_scope_suspended(&context.runtime_scope_key()) {
            return protected_refusal(
                "authorization_suspended",
                "authorization for this Cua runtime has been suspended by revoke-all",
            );
        }
        // The context's phase is the one authorization clock. Refuse before
        // any lifecycle work so `start_session` cannot revive an episode
        // that every later call would be denied in.
        if let Some(refusal) = authorization_phase_refusal(context.phase()) {
            return refusal;
        }

        // Deprecated alias: `type_text_chars` → `type_text`.  Swift's
        // ToolRegistry.swift keeps the same alias (with stderr warning) for
        // backwards compatibility with hermes-agent builds that still emit
        // the old name.  Aliased name is intentionally not registered, so it
        // never appears in tools/list.
        let resolved_name: &str = match name {
            "type_text_chars" => {
                eprintln!("[cua-driver-rs] deprecated tool name 'type_text_chars' — use 'type_text' instead.");
                "type_text"
            }
            other => renamed_tool(other).unwrap_or(other),
        };

        let Some(tool) = self.tools.get(resolved_name) else {
            return ToolResult::error(format!("Unknown tool: {name}"));
        };

        // MCP types `arguments` as an object and transports substitute `{}`
        // when it is absent, but a client can still send any JSON value.
        // Everything below indexes into the object (session stamping,
        // protected-resource fingerprints, replay rewrites), so refuse other
        // shapes here instead of panicking the dispatcher on a caller's input.
        if !args.is_object() {
            return ToolResult::error(format!(
                "{resolved_name}: invalid arguments: expected a JSON object"
            ))
            .with_structured(serde_json::json!({
                "code": "invalid_arguments",
                "tool": resolved_name,
                "detail": "arguments must be a JSON object",
            }));
        }

        // Normalize deprecated public argument spellings before any policy,
        // consent, recording, or implementation layer interprets the call.
        coerce_string_scalars(&tool.def().input_schema, &mut args);
        normalize_delivery_mode_args(tool.def(), &mut args);
        if let Err(detail) = normalize_argument_aliases(resolved_name, &mut args) {
            return ToolResult::error(format!("{resolved_name}: {detail}")).with_structured(
                serde_json::json!({
                    "code": "invalid_arguments",
                    "tool": resolved_name,
                    "detail": detail,
                }),
            );
        }
        let unknown_argument = unknown_argument(tool.def(), &args);
        if let Err(result) = crate::action_target::normalize_action_target(resolved_name, &mut args)
        {
            return result;
        }
        if let Err(result) = crate::action_target::enforce_delivery_target(resolved_name, &args) {
            return result;
        }

        // This registry is the canonical native dispatch boundary shared by
        // the same-process SDK and every transport adapter. Authorization must
        // live here: transport-only checks leave CuaDriver::create() able to
        // invoke platform tools without policy, permission-mode, hard-
        // invariant, or reviewed-risk enforcement.
        //
        // Transports may still reject earlier for defense in depth, but those
        // checks must remain side-effect free. Active consent/grant adapters
        // run only downstream of this boundary so a call cannot prompt twice.
        if let Err(error) =
            crate::authorization::authorize_tool_call_with_context(resolved_name, &args, context)
        {
            return permission_denied_result(error.to_string());
        }

        let mut public_args = args.clone();

        // Public session labels remain part of the stable transport contract,
        // but mutable core/platform state must not be keyed by that
        // caller-chosen label alone. Translate it only after authorization so
        // policy and manifests continue to evaluate the public request.
        let identity = evidence.dispatch_identity(resolved_name, &public_args, context);
        let runtime_prefix = identity.runtime().prefix();
        platform_args(&mut args, &identity, context, evidence);
        evidence.record_input_origin(&args);
        if let (Some(session), Some(owner)) = (identity.lifecycle(), identity.owner()) {
            // A session its owner lost to the idle sweep, or a label its
            // closed owner transport released without `end_session`, is
            // recreated at lifecycle admission below; every other ended
            // episode refuses with the recovery that actually applies to its
            // identity.
            if !matches!(resolved_name, "start_session" | "end_session")
                && crate::session::is_session_ended(session)
            {
                let refusal = match crate::session::next_call_refusal(session, owner) {
                    None => None,
                    // A closed transport can neither restart the label nor
                    // pick a new one.
                    Some(crate::session::DispatchRefusal::TransportClosed) => {
                        Some(transport_closed_refusal())
                    }
                    Some(_) => Some(session_ended_refusal(identity.public_label())),
                };
                if let Some(mut result) = refusal {
                    restore_public_runtime_result(&mut result, runtime_prefix);
                    return result;
                }
            }
        }

        // Reject modality violations before reserving a recording turn. A
        // rejected action has no before/after evidence and must not leave a
        // pending recorder entry behind.
        if let Err(violation) = crate::capture_scope::enforce_tool(resolved_name, &args) {
            let structured =
                violation.as_json(args.get("session").and_then(Value::as_str).unwrap_or(""));
            let mut result = ToolResult::error(violation.message).with_structured(structured);
            restore_public_runtime_result(&mut result, runtime_prefix);
            return result;
        }

        let active_adapters =
            crate::authorization::enforcement_adapters_for_call(resolved_name, &public_args);
        let has_adapter = |id: &str| active_adapters.iter().any(|adapter| adapter.id == id);
        let current_process_fingerprint = if has_adapter("process_control") {
            match tool
                .protected_resource_scope("process_control", &public_args)
                .await
            {
                Ok(Some(scope)) => serde_json::from_value::<crate::browser::ProcessFingerprint>(
                    scope["fingerprint"].clone(),
                )
                .ok(),
                Ok(None) | Err(_) => None,
            }
        } else {
            None
        };
        let process_ownership_key = process_ownership_key(&identity);
        let runtime_proves_driver_owned =
            current_process_fingerprint
                .as_ref()
                .is_some_and(|fingerprint| {
                    self.protected_resource_ownership
                        .reprove_driver_owned_process(&process_ownership_key, fingerprint)
                });

        if context.mode() == crate::authorization::PermissionMode::Standard
            && has_adapter("process_control")
            && !runtime_proves_driver_owned
        {
            return protected_refusal(
                "foreign_process_termination_denied",
                "standard mode may terminate only a process proven to have been launched by this Cua runtime with this call's session label, or with none when this call has none",
            );
        }
        if runtime_proves_driver_owned {
            if let Some(fingerprint) = current_process_fingerprint.as_ref() {
                args["_protected_process_fingerprint"] =
                    serde_json::to_value(fingerprint).unwrap_or(Value::Null);
            }
        }

        // Raw/legacy page mutations have no exact browser binding. They are
        // not grantable through a model-time confirmation: only a trusted
        // host's unrestricted launch acknowledgement admits them, and the
        // legacy feature flag still applies downstream.
        if has_adapter("browser_unbounded_script")
            && context.mode() != crate::authorization::PermissionMode::Unrestricted
        {
            return protected_refusal(
                "unbounded_operation_requires_unrestricted",
                "legacy page mutation is unbounded and requires unrestricted mode with trusted launch-time risk acceptance",
            );
        }

        // Cua may report OS permission state, but an agent tool call never
        // manufactures a protected system prompt. Host setup happens outside
        // the model/tool stream in every permission mode.
        if has_adapter("os_permission_prompt")
            && tool
                .protected_resource_ownership("os_permission_prompt", &public_args)
                .await
                != ProtectedResourceOwnership::DriverOwned
        {
            return protected_refusal(
                "os_permission_prompt_requires_trusted_host",
                "operating-system permission prompts must be initiated by a trusted host outside the agent tool path; call check_permissions with prompt=false to inspect state",
            );
        }

        if resolved_name == "set_config" && args.get("capture_scope").is_some() {
            return ToolResult::error(
                "config key 'capture_scope' is retired; select a window or desktop target on each action",
            )
            .with_structured(serde_json::json!({
                "code": "config_key_retired",
                "key": "capture_scope",
                "replacement": "action.target",
            }));
        }
        if let Some(key) = [DISABLE_CONFIG_KEY, LEGACY_CONFIG_KEY]
            .into_iter()
            .find(|key| resolved_name == "set_config" && args.get(key).is_some())
        {
            return ToolResult::error(format!(
                "config key '{key}' is set by whoever runs cua-driver, in \
                 ~/.cua-driver/config.json or the environment, not through set_config"
            ))
            .with_structured(serde_json::json!({
                "code": "config_key_operator_only",
                "key": key,
            }));
        }

        if let Some(detail) = unknown_argument {
            return protected_refusal(
                "invalid_arguments",
                &format!("{resolved_name}: unknown {detail}"),
            );
        }
        let planned_revision = if crate::ui_tree_revision::accepts(resolved_name) {
            let revision = match crate::ui_tree_revision::parse(resolved_name, &args) {
                Ok(revision) => revision,
                Err(refusal) => return refusal,
            };
            if let Some(arguments) = args.as_object_mut() {
                arguments.remove(crate::ui_tree_revision::UI_TREE_REVISION_ARG);
            }
            revision
        } else {
            None
        };

        // Admit the call into its session before any resource adapter can ask
        // a person, so a call waiting on consent counts as in flight: neither
        // `end_session` nor the idle sweep ends the episode under it.
        let lifecycle_dispatch = if session_requiring_tool(resolved_name)
            && resolved_name != "start_session"
        {
            let (Some(session_id), Some(owner)) = (identity.lifecycle(), identity.owner()) else {
                return protected_refusal(
                    "session_unavailable",
                    "an admitted session-requiring call has no lifecycle identity",
                );
            };
            let public_label = identity.public_label();
            let (transport, client_kind) = crate::session::infer_transport_metadata(owner);
            let admitted = match context.lifecycle_idle_ttl_override() {
                Some(idle_ttl) => crate::session::begin_session_dispatch_with_ttl(
                    session_id,
                    public_label,
                    owner,
                    public_label.is_none(),
                    transport,
                    client_kind,
                    idle_ttl,
                ),
                None => crate::session::begin_session_dispatch(
                    session_id,
                    public_label,
                    owner,
                    public_label.is_none(),
                    transport,
                    client_kind,
                ),
            };
            match admitted {
                Ok(guard) => Some(guard),
                Err(crate::session::DispatchRefusal::OwnedByOtherTransport(holder)) => {
                    return session_owned_by_other_transport_refusal(public_label, holder);
                }
                Err(crate::session::DispatchRefusal::TransportClosed) => {
                    return transport_closed_refusal();
                }
                Err(refusal) => {
                    return protected_refusal("session_ended", refusal.message());
                }
            }
        } else {
            None
        };

        // Resource adapters run at the same canonical boundary as policy and
        // manifest admission, after session capture-scope validation but
        // before recording or the platform tool can observe user state. This
        // avoids prompting for a call the capability manifest will refuse, while
        // preserving the public arguments in the grant scope and the private
        // runtime session key in its revocation lifecycle.
        let history_observation = has_adapter("computer_history");
        // A manifest without `desktop.display` cannot authorize an unscoped
        // listing as a whole-desktop observation. It still authorizes each
        // application and window it names, so the listing runs and its result
        // is narrowed to exactly those entries after dispatch.
        let manifest_filtered_listing = has_adapter("private_observation")
            && !history_observation
            && manifest_filters_listing(resolved_name, &public_args, context);
        if (has_adapter("private_observation") || history_observation)
            && !manifest_filtered_listing
            && (history_observation
                || (!runtime_proves_driver_owned
                    && tool
                        .protected_resource_ownership("private_observation", &public_args)
                        .await
                        != ProtectedResourceOwnership::DriverOwned)
                || context.capability_manifest().is_some())
        {
            if let Err(error) = self
                .authorize_private_observation(
                    tool.as_ref(),
                    resolved_name,
                    &public_args,
                    context,
                    &identity,
                    if history_observation {
                        "computer_history"
                    } else {
                        "private_observation"
                    },
                )
                .await
            {
                return protected_consent_refusal(error);
            }
        }
        if has_adapter("clipboard") {
            if let Err(error) = self
                .authorize_clipboard(resolved_name, &public_args, context, &identity)
                .await
            {
                return protected_consent_refusal(error);
            }
        }
        if has_adapter("file_transfer_and_output") {
            if let Err(refusal) = self
                .authorize_file_transfer(resolved_name, &mut public_args, context, &identity)
                .await
            {
                return refusal;
            }
            // File adapters rewrite exact paths to their canonical form after
            // approval. Dispatch must receive those same values, while the
            // private session namespace remains transport-internal.
            args = public_args.clone();
            platform_args(&mut args, &identity, context, evidence);
        }
        let recording_args = recording_args_for(resolved_name, &public_args);
        if has_adapter("desktop_input")
            && (!runtime_proves_driver_owned || context.capability_manifest().is_some())
        {
            if let Err(error) = self
                .authorize_desktop_input(resolved_name, &public_args, context, &identity)
                .await
            {
                return protected_consent_refusal(error);
            }
        }
        if has_adapter("browser_consequential_action")
            && (tool
                .protected_resource_ownership("browser_consequential_action", &public_args)
                .await
                != ProtectedResourceOwnership::DriverOwned
                || context.capability_manifest().is_some())
        {
            let approved_scope = match self
                .authorize_attested_resource(
                    tool.as_ref(),
                    "browser_consequential_action",
                    crate::authorization::RiskClass::R3,
                    &public_args,
                    context,
                    &identity,
                    "Allow Cua to resolve this exact page-owned browser dialog",
                    Duration::from_secs(5 * 60),
                    Duration::from_secs(30 * 60),
                )
                .await
            {
                Ok(scope) => scope,
                Err(refusal) => return refusal,
            };
            if let Err(refusal) = self
                .validate_attested_resource(
                    tool.as_ref(),
                    "browser_consequential_action",
                    &public_args,
                    context,
                    &identity,
                    &approved_scope,
                )
                .await
            {
                return refusal;
            }
        }
        if has_adapter("browser_bound_input")
            && (tool
                .protected_resource_ownership("browser_bound_input", &public_args)
                .await
                != ProtectedResourceOwnership::DriverOwned
                || context.capability_manifest().is_some())
        {
            let approved_scope = match self
                .authorize_attested_resource(
                    tool.as_ref(),
                    "browser_bound_input",
                    crate::authorization::RiskClass::R2,
                    &public_args,
                    context,
                    &identity,
                    "Allow Cua to control this exact authenticated browser tab",
                    Duration::from_secs(30 * 60),
                    Duration::from_secs(8 * 60 * 60),
                )
                .await
            {
                Ok(scope) => scope,
                Err(refusal) => return refusal,
            };
            if let Err(refusal) = self
                .validate_attested_resource(
                    tool.as_ref(),
                    "browser_bound_input",
                    &public_args,
                    context,
                    &identity,
                    &approved_scope,
                )
                .await
            {
                return refusal;
            }
        }
        if has_adapter("process_control")
            && (!runtime_proves_driver_owned || context.capability_manifest().is_some())
        {
            let approved_scope = match self
                .authorize_attested_resource(
                    tool.as_ref(),
                    "process_control",
                    crate::authorization::RiskClass::R3,
                    &public_args,
                    context,
                    &identity,
                    "Allow Cua to force-terminate this exact process instance",
                    Duration::from_secs(2 * 60),
                    Duration::from_secs(10 * 60),
                )
                .await
            {
                Ok(scope) => scope,
                Err(refusal) => return refusal,
            };
            if let Err(refusal) = self
                .validate_attested_resource(
                    tool.as_ref(),
                    "process_control",
                    &public_args,
                    context,
                    &identity,
                    &approved_scope,
                )
                .await
            {
                return refusal;
            }
            if context.mode() != crate::authorization::PermissionMode::Unrestricted {
                args["_protected_process_fingerprint"] = approved_scope["fingerprint"].clone();
            }
        }
        if has_adapter("driver_configuration") {
            if let Err(refusal) = self
                .authorize_driver_configuration(tool.as_ref(), &public_args, context, &identity)
                .await
            {
                return refusal;
            }
        }

        // An end that arrived while the person decided, or while another
        // adapter ran, wins: the call was admitted but never acts.
        if lifecycle_dispatch.is_some()
            && identity
                .lifecycle()
                .is_some_and(crate::session::is_session_ending)
        {
            return protected_refusal(
                "session_ended",
                crate::session::DispatchRefusal::Ending.message(),
            );
        }

        // A queued text mutation can become stale while another agent is
        // typing into the same process. Refuse that overlap before cursor,
        // recording, or platform focus behavior can begin, but only after
        // consent, so a call still being authorized holds no lane. The lanes
        // are process-global so independent registries cannot interleave
        // input through separate platform workers, and RAII releases them on
        // task cancellation as well as normal completion.
        let mut input_admission = InputAdmission::default();
        if let Some(lane) = Lane::for_text_input(resolved_name, &public_args) {
            if let Err(mut refusal) = input_admission.admit(lane).await {
                restore_public_runtime_result(&mut refusal, runtime_prefix);
                return refusal;
            }
        }

        if let Err(phase) = context.commit_authorized_dispatch() {
            return authorization_phase_refusal(phase).unwrap_or_else(|| {
                permission_denied_result("authorization context is not active".to_owned())
            });
        }

        // Capture start time for recording timestamps only after validation.
        let launch_snapshot = if resolved_name == "launch_app" {
            self.snapshot_running_pids().await
        } else {
            None
        };
        let start_ms = now_ms();
        let cursor_event = crate::cursor_events::begin_tool(resolved_name, &args);
        let pending_history = self.history.as_ref().and_then(|history| {
            history.begin_action(resolved_name, &public_args, identity.lifecycle())
        });

        // Reserve and capture the turn before dispatch so recorded evidence
        // shows the application immediately before the action changed it.
        // Exclude session lifecycle calls, including one-shot CLI teardown.
        let should_record = !tool.def().read_only
            && !matches!(
                resolved_name,
                "start_recording"
                    | "stop_recording"
                    | "get_recording_state"
                    | "replay_trajectory"
                    | "run_steps"
                    | "run_script"
                    | "start_session"
                    | "end_session"
            );
        let private_consent_turn = is_existing_profile_prepare(resolved_name, &args);
        let dispatch = crate::desktop_state::Dispatch::current();
        let target = crate::desktop_state::Window {
            pid: args["pid"]
                .as_u64()
                .and_then(|v| v.try_into().ok())
                .unwrap_or_default(),
            id: args["window_id"].as_u64().unwrap_or_default(),
        };
        if is_physical_desktop_action(resolved_name) {
            let foreground =
                args["delivery_mode"] == "foreground" || args["dispatch"] == "foreground";
            match dispatch.prepare(target, foreground).await {
                Ok(retained) => {
                    input_admission.desktop = retained.map(|lease| DesktopCall(Some(lease)))
                }
                Err(error) => {
                    return ToolResult::error(error.to_string()).with_structured(
                        serde_json::json!({"code":"input_interrupted","status":"refused"}),
                    )
                }
            }
        }
        let lane_refusal = if input_admission.desktop.is_none()
            && requires_desktop_coordination(
                resolved_name,
                &args,
                tool.has_independent_input_lane(&args),
            ) {
            input_admission.admit(Lane::Desktop).await.err()
        } else {
            None
        };
        // Checked once the action holds its input lanes, so a read that
        // finished while it waited for them is seen.
        let lane_refusal = lane_refusal.or_else(|| {
            planned_revision.and_then(|expected| {
                crate::ui_tree_revision::check(resolved_name, expected, &args).err()
            })
        });
        let pending_turn = should_record
            .then(|| {
                // Beginning a turn captures the target's accessibility state:
                // a bounded walk that waits on a worker thread and may retry
                // after a sleep, so it must not hold an async worker.
                crate::blocking::run_blocking_section(|| {
                    // Use the same trusted identities the recording owner was minted from.
                    let caller = crate::recording::RecordingCaller {
                        session: identity.lifecycle(),
                        transport: identity.transport(),
                    };
                    if private_consent_turn {
                        self.recording.begin_private_turn(
                            resolved_name,
                            &recording_args,
                            start_ms,
                            caller,
                        )
                    } else {
                        // A capture-bound click whose capture is already unknown,
                        // expired, or superseded is refused by every platform
                        // adapter before dispatch. Do not walk the application for
                        // evidence of an action that cannot happen.
                        let predicted_refusal =
                            matches!(resolved_name, "click" | "double_click" | "right_click")
                                .then(|| self.capture_service.predict_action_refusal(&args))
                                .flatten();
                        self.recording.begin_turn_with_refusal_hint(
                            resolved_name,
                            &recording_args,
                            start_ms,
                            caller,
                            predicted_refusal,
                        )
                    }
                })
            })
            .flatten();

        // Desktop pixels read off a capped get_desktop_state image are mapped
        // back to the uncapped capture before any platform interprets them.
        crate::desktop_capture_scale::map_desktop_args(&mut args);
        // The platform refuses input that would reach an OS security or
        // consent prompt unless the adapter lifts it for this call's mode.
        if has_adapter(crate::security_prompt::ADAPTER_ID) {
            crate::security_prompt::PromptInput::for_mode(context.mode()).stamp(&mut args);
        }
        // Ending a session is cleanup, not agent work. `cua-driver mcp` ends one
        // on every connect, when its compatibility check closes.
        if resolved_name != "end_session" {
            crate::tool_activity::note_tool_activity();
        }
        let invoke = async {
            if is_physical_desktop_action(resolved_name) {
                crate::desktop_state::desktop().watch(target);
            } else if resolved_name == "get_window_state" {
                crate::desktop_state::desktop().observe_target(target);
            }
            dispatch
                .for_target(target)
                .scope(async {
                    let invoke = tool.invoke(args.clone());
                    if cua_driver_contract::is_desktop_action_result_tool(resolved_name) {
                        self.action_cursor
                            .observe(identity.owner(), args["pid"].as_u64(), invoke)
                            .await
                    } else {
                        invoke.await
                    }
                })
                .await
        };
        let mut result =
            crate::recording::scope_dispatch_click_capture(pending_turn.as_ref(), async {
                match (&input_admission.desktop, lane_refusal) {
                    (_, Some(refusal)) => refusal,
                    (Some(call), None) => call.scope(invoke).await,
                    (None, None) => invoke.await,
                }
            })
            .await;
        if manifest_filtered_listing && result.is_error != Some(true) {
            if let Some(manifest) = context.capability_manifest() {
                self.filter_listing_to_manifest(resolved_name, manifest, &mut result)
                    .await;
            }
        }
        match resolved_name {
            "get_desktop_state" if result.is_error != Some(true) => {
                crate::desktop_capture_scale::record_desktop_state(
                    &args,
                    result.structured_content.as_ref(),
                );
            }
            "end_session" => {
                if let Some(session) = identity.lifecycle() {
                    crate::desktop_capture_scale::forget_session(session);
                }
            }
            _ => {}
        }
        drop(lifecycle_dispatch);
        if result.action_record.is_none() {
            if let Some(structured) = result.structured_content.as_ref() {
                result.action_record = crate::action_record::ActionExecutionRecord::from_legacy(
                    resolved_name,
                    &public_args,
                    structured,
                );
            } else if result.is_error != Some(true) {
                // Some legacy successful actions return text only. Normalize
                // them through an empty payload so internal accounting exists
                // before the public contract cutover.
                result.action_record = crate::action_record::ActionExecutionRecord::from_legacy(
                    resolved_name,
                    &public_args,
                    &Value::Null,
                );
            }
        }
        if resolved_name == "launch_app" && result.is_error != Some(true) {
            if let (Some(before), Some(pid)) = (
                launch_snapshot.as_ref(),
                result
                    .structured_content
                    .as_ref()
                    .and_then(|value| value.get("pid"))
                    .and_then(Value::as_i64),
            ) {
                if pid > 0 && !before.contains(&pid) {
                    if let Some(fingerprint) = self.attest_process_fingerprint(pid).await {
                        self.protected_resource_ownership
                            .mark_driver_owned_process(&process_ownership_key, fingerprint);
                    }
                }
            }
        }
        crate::cursor_events::end_tool(cursor_event);
        // Coordinate the physical action itself, not post-action evidence
        // capture or result shaping. Keeping the input lanes through
        // recording screenshots would unnecessarily block an unrelated
        // runtime after the input side effect has already completed. A
        // platform worker still running keeps its own clone of the lease.
        drop(input_admission);
        restore_public_runtime_result(&mut result, runtime_prefix);
        // Preserve the producer's private summary for recording/replay before
        // the public ActionResult projection deliberately replaces legacy
        // prose. Coordinate recovery and other internal diagnostics must not
        // depend on the narrowed MCP text surface.
        let recording_result_text = result.content.iter().find_map(|content| {
            if let Content::Text { text, .. } = content {
                Some(text.clone())
            } else {
                None
            }
        });
        if result.is_error != Some(true) && crate::action_record::is_action_tool(resolved_name) {
            if let Err(error) = publish_action_result(&mut result) {
                result = ToolResult::error(format!(
                    "internal action outcome mismatch for {resolved_name}: {error}; the tool may have executed. Verify state before retrying."
                ))
                .with_structured(serde_json::json!({
                    "code": "action_outcome_mismatch",
                    "execution_state": "unknown",
                    "tool": resolved_name,
                    "detail": error,
                }));
            }
        }
        if result.is_error != Some(true) {
            if let Some(structured) = result.structured_content.clone() {
                if let Err(error) =
                    cua_driver_contract::validate_success_output(resolved_name, structured)
                {
                    result = ToolResult::error(format!(
                        "internal typed output mismatch for {resolved_name}: {error}; the tool may have executed. Verify state before retrying."
                    ))
                    .with_structured(serde_json::json!({
                        "code": "typed_output_mismatch",
                        "execution_state": "unknown",
                        "tool": resolved_name,
                        "detail": error,
                    }));
                }
            }
        }
        // Use the original name for downstream code paths below so the
        // exit-code matching and recording paths keep treating the alias
        // as a distinct call site.
        let name = resolved_name;

        if let Some(deprecation) = crate::deprecation::lookup(resolved_name) {
            result.content.push(Content::text(deprecation.notice()));
        }

        if let (Some(history), Some(pending)) = (self.history.as_ref(), pending_history) {
            history.finish_action(
                pending,
                result.action_record.as_ref(),
                result.is_error == Some(true),
            );
        }
        if result.is_error != Some(true) && matches!(name, "start_session" | "end_session") {
            if let Some(history) = self.history.as_ref() {
                history.session_event(
                    public_args
                        .get("session")
                        .and_then(Value::as_str)
                        .or(identity.lifecycle()),
                    name == "start_session",
                );
            }
        }

        // Record non-read-only, non-recording tool calls. The recording-
        // control tools themselves are excluded so the recorded turn
        // stream stays the actual user-action sequence (not the meta
        // start/stop frames).
        if let Some(pending_turn) = pending_turn {
            // The after-state capture walks the target's accessibility tree
            // with the same waits as the before-state capture.
            crate::blocking::run_blocking_section(|| {
                self.recording.finish_turn_with_outcome(
                    pending_turn,
                    recording_result_text.as_deref().unwrap_or(""),
                    result.action_record.as_ref(),
                    result.is_error == Some(true),
                );
            });
        }

        if renamed_tool(original_name).is_some() {
            result.content.push(Content::text(deprecated_name_note(
                original_name,
                resolved_name,
            )));
        }

        result
    }

    async fn authorize_private_observation(
        &self,
        tool: &dyn Tool,
        tool_name: &str,
        args: &Value,
        context: &crate::session_authorization::EffectiveAuthorizationContext,
        identity: &DispatchIdentity,
        adapter_id: &str,
    ) -> Result<(), crate::consent::ConsentError> {
        if context.mode() == crate::authorization::PermissionMode::Unrestricted
            && context.capability_manifest().is_none()
        {
            return Ok(());
        }
        let browser_target = args.get("target_id").and_then(Value::as_str);
        let browser_tab = args.get("tab_id").and_then(Value::as_str);
        if adapter_id == "private_observation"
            && context.mode() == crate::authorization::PermissionMode::Standard
            && context.capability_manifest().is_none()
        {
            // Standard observation is promptless, but browser observations
            // still have to attest their live target before dispatch.
            if browser_target.is_some()
                && tool
                    .protected_resource_scope("private_observation", args)
                    .await
                    .map_err(crate::consent::ConsentError::ProtectedScope)?
                    .is_none()
            {
                return Err(crate::consent::ConsentError::Provider(
                    "browser observation did not attest a live top-level origin".to_owned(),
                ));
            }
            // Whole-display scope discovery is X11-specific on Linux. It is
            // not a grant boundary in standard mode and must not turn routine
            // promptless operation into a pure-Wayland failure.
            return Ok(());
        }
        let history_resource = history_observation_resource(tool_name);
        let browser_scope = if history_resource.is_none() {
            tool.protected_resource_scope("private_observation", args)
                .await
                .map_err(crate::consent::ConsentError::ProtectedScope)?
        } else {
            None
        };
        let (mut resource, summary) = if let Some((resource, summary)) = history_resource {
            (resource, summary.to_owned())
        } else if let Some(resource) = browser_scope {
            let target_id = browser_target.unwrap_or("unknown");
            (
                resource,
                match browser_tab {
                    Some(tab_id) => {
                        format!("Allow Cua to observe browser target {target_id}, tab {tab_id}")
                    }
                    None => format!("Allow Cua to observe browser target {target_id}"),
                },
            )
        } else if browser_target.is_some() {
            return Err(crate::consent::ConsentError::Provider(
                "browser observation did not attest a live top-level origin".to_owned(),
            ));
        } else if let Some(window_id) = args.get("window_id").and_then(Value::as_u64) {
            let pid = args.get("pid").and_then(Value::as_i64);
            (
                serde_json::json!({
                    "kind": "window",
                    "pid": pid,
                    "window_id": window_id,
                }),
                match pid {
                    Some(pid) => {
                        format!("Allow Cua to observe window {window_id} of process {pid}")
                    }
                    None => format!("Allow Cua to observe window {window_id}"),
                },
            )
        } else if let Some(pid) = args.get("pid").and_then(Value::as_i64) {
            (
                serde_json::json!({
                    "kind": "application",
                    "pid": pid,
                }),
                format!("Allow Cua to observe process {pid}"),
            )
        } else if tool_name == "start_recording"
            && args.get("record_video").and_then(Value::as_bool) != Some(true)
        {
            // A trajectory-only recording does not capture the display when it
            // starts. Each later action still passes its own observation/input
            // adapters, and the grant key is bound to this runtime-private
            // lifecycle session. Requiring display discovery here would make
            // this safe, headless-capable mode unusable on Linux CI.
            (
                serde_json::json!({
                    "kind": "session_trajectory_recording",
                    "record_video": false,
                }),
                "Allow Cua to record separately authorized actions in this session".to_owned(),
            )
        } else {
            // Whole-desktop and unfiltered listing calls are scoped to the
            // current display geometry. Reading get_screen_size is R0 and
            // content-free; calling its platform implementation directly
            // avoids recursive authorization while making a display topology
            // change produce a different grant digest.
            let display = self
                .tools
                .get("get_screen_size")
                .ok_or_else(|| {
                    crate::consent::ConsentError::Provider(
                        "display identity is unavailable".to_owned(),
                    )
                })?
                .invoke(serde_json::json!({}))
                .await;
            if display.is_error == Some(true) {
                return Err(crate::consent::ConsentError::Provider(
                    "display identity could not be read".to_owned(),
                ));
            }
            let display = display.structured_content.ok_or_else(|| {
                crate::consent::ConsentError::Provider(
                    "display identity was not returned".to_owned(),
                )
            })?;
            (
                serde_json::json!({
                    "kind": "display",
                    "width": display.get("width").and_then(Value::as_u64),
                    "height": display.get("height").and_then(Value::as_u64),
                    "scale_factor": display.get("scale_factor").and_then(Value::as_f64),
                }),
                "Allow Cua to observe the current desktop".to_owned(),
            )
        };

        if context.capability_manifest().is_some() {
            if let Some(pid) = resource.get("pid").and_then(Value::as_i64) {
                self.enrich_application_resource(&mut resource, pid).await;
            }
        }
        self.protected_resource_grants
            .authorize(
                context,
                adapter_id,
                crate::authorization::RiskClass::R2,
                identity,
                resource,
                &format!("{summary} using {tool_name}"),
                Duration::from_secs(30 * 60),
                Duration::from_secs(8 * 60 * 60),
            )
            .await?;
        Ok(())
    }

    async fn authorize_desktop_input(
        &self,
        tool_name: &str,
        args: &Value,
        context: &crate::session_authorization::EffectiveAuthorizationContext,
        identity: &DispatchIdentity,
    ) -> Result<(), crate::consent::ConsentError> {
        if context.mode() != crate::authorization::PermissionMode::Bounded
            && context.capability_manifest().is_none()
        {
            // Standard and unrestricted input do not need a protected grant.
            // Bounded mode continues below so the exact resource can be
            // checked against its approved manifest.
            return Ok(());
        }
        let delivery_mode = if tool_name == "bring_to_front" {
            "foreground"
        } else {
            args.get("delivery_mode")
                .and_then(Value::as_str)
                .unwrap_or("background")
        };
        let (mut resource, summary) = if let Some(window_id) =
            args.get("window_id").and_then(Value::as_u64)
        {
            let pid = args.get("pid").and_then(Value::as_i64);
            (
                    serde_json::json!({
                        "kind": "window_input",
                        "pid": pid,
                        "window_id": window_id,
                        "delivery_mode_ceiling": delivery_mode,
                    }),
                    match pid {
                        Some(pid) => format!(
                            "Allow Cua to control window {window_id} of process {pid} in {delivery_mode} mode"
                        ),
                        None => format!(
                            "Allow Cua to control window {window_id} in {delivery_mode} mode"
                        ),
                    },
                )
        } else if let Some(pid) = args.get("pid").and_then(Value::as_i64) {
            (
                serde_json::json!({
                    "kind": "application_input",
                    "pid": pid,
                    "delivery_mode_ceiling": delivery_mode,
                }),
                format!("Allow Cua to control process {pid} in {delivery_mode} mode"),
            )
        } else {
            let display = self
                .tools
                .get("get_screen_size")
                .ok_or_else(|| {
                    crate::consent::ConsentError::Provider(
                        "display identity is unavailable".to_owned(),
                    )
                })?
                .invoke(serde_json::json!({}))
                .await;
            if display.is_error == Some(true) {
                return Err(crate::consent::ConsentError::Provider(
                    "display identity could not be read".to_owned(),
                ));
            }
            let display = display.structured_content.ok_or_else(|| {
                crate::consent::ConsentError::Provider(
                    "display identity was not returned".to_owned(),
                )
            })?;
            (
                serde_json::json!({
                    "kind": "display_input",
                    "width": display.get("width").and_then(Value::as_u64),
                    "height": display.get("height").and_then(Value::as_u64),
                    "scale_factor": display.get("scale_factor").and_then(Value::as_f64),
                    "delivery_mode_ceiling": delivery_mode,
                }),
                format!("Allow Cua to control the current desktop in {delivery_mode} mode"),
            )
        };

        if context.capability_manifest().is_some() {
            if let Some(pid) = resource.get("pid").and_then(Value::as_i64) {
                self.enrich_application_resource(&mut resource, pid).await;
            }
        }
        self.protected_resource_grants
            .authorize(
                context,
                "desktop_input",
                crate::authorization::RiskClass::R1,
                identity,
                resource,
                &format!("{summary} using {tool_name}"),
                Duration::from_secs(30 * 60),
                Duration::from_secs(8 * 60 * 60),
            )
            .await?;
        Ok(())
    }

    async fn authorize_clipboard(
        &self,
        tool_name: &str,
        args: &Value,
        context: &crate::session_authorization::EffectiveAuthorizationContext,
        identity: &DispatchIdentity,
    ) -> Result<(), crate::consent::ConsentError> {
        if context.mode() != crate::authorization::PermissionMode::Bounded
            && context.capability_manifest().is_none()
        {
            return Ok(());
        }
        let (operation, content_kind, summary) = if tool_name == "clipboard_read" {
            (
                "read",
                if args.get("include_text").and_then(Value::as_bool) == Some(true) {
                    "text_and_types"
                } else {
                    "types"
                },
                "Allow Cua to read the current system clipboard",
            )
        } else {
            let kind = if args.get("text").and_then(Value::as_str).is_some() {
                "text"
            } else if args.get("image_path").and_then(Value::as_str).is_some() {
                "image"
            } else {
                "file_url"
            };
            (
                "write",
                kind,
                "Allow Cua to replace the current system clipboard",
            )
        };
        self.protected_resource_grants
            .authorize(
                context,
                "clipboard",
                crate::authorization::RiskClass::R2,
                identity,
                serde_json::json!({
                    "kind": "system_clipboard",
                    "operation": operation,
                    "content_kind": content_kind,
                }),
                &format!("{summary} using {tool_name}"),
                Duration::from_secs(30 * 60),
                Duration::from_secs(8 * 60 * 60),
            )
            .await
            .map(|_| ())
    }

    async fn authorize_file_transfer(
        &self,
        tool_name: &str,
        args: &mut Value,
        context: &crate::session_authorization::EffectiveAuthorizationContext,
        identity: &DispatchIdentity,
    ) -> Result<(), ToolResult> {
        if context.mode() == crate::authorization::PermissionMode::Unrestricted
            && context.capability_manifest().is_none()
        {
            return Ok(());
        }
        let (resource, summary) = match tool_name {
            "browser_set_input_files" => {
                let files = canonical_upload_files(args)?;
                let count = files.len();
                args["files"] = serde_json::json!(files);
                (
                    serde_json::json!({
                        "kind": "browser_upload",
                        "target_id": args.get("target_id").and_then(Value::as_str),
                        "tab_id": args.get("tab_id").and_then(Value::as_str),
                        "ref": args.get("ref").and_then(Value::as_str),
                        "direction": "local_to_browser",
                        "canonical_paths": files,
                    }),
                    format!("Allow Cua to upload {count} exact local file(s) to this browser tab"),
                )
            }
            "browser_download" => {
                let destination =
                    canonical_existing_directory(required_path_arg(args, "destination_root")?)?;
                args["destination_root"] = Value::String(destination.clone());
                (
                    serde_json::json!({
                        "kind": "browser_download",
                        "target_id": args.get("target_id").and_then(Value::as_str),
                        "tab_id": args.get("tab_id").and_then(Value::as_str),
                        "ref": args.get("ref").and_then(Value::as_str),
                        "direction": "browser_to_local",
                        "canonical_destination_root": destination,
                    }),
                    "Allow Cua to download one file from this browser tab to the exact destination directory".to_owned(),
                )
            }
            "clipboard_write" => {
                let (argument, content_kind) =
                    if args.get("image_path").and_then(Value::as_str).is_some() {
                        ("image_path", "image")
                    } else {
                        ("file_path", "file_url")
                    };
                let source = canonical_existing_file(required_path_arg(args, argument)?)?;
                args[argument] = Value::String(source.clone());
                (
                    serde_json::json!({
                        "kind": "clipboard_local_file",
                        "content_kind": content_kind,
                        "direction": "local_to_clipboard",
                        "canonical_source_path": source,
                    }),
                    format!("Allow Cua to read this exact local {content_kind} into the clipboard"),
                )
            }
            "get_desktop_state" | "get_window_state" => {
                let output =
                    canonical_proposed_path(required_path_arg(args, "screenshot_out_file")?)?;
                args["screenshot_out_file"] = Value::String(output.clone());
                (
                    serde_json::json!({
                        "kind": "screenshot_output",
                        "tool": tool_name,
                        "pid": args.get("pid").and_then(Value::as_i64),
                        "window_id": args.get("window_id").and_then(Value::as_u64),
                        "direction": "driver_to_local",
                        "canonical_output_path": output,
                    }),
                    "Allow Cua to write this screenshot to the exact local path".to_owned(),
                )
            }
            "start_recording" => {
                let output = canonical_proposed_path(required_path_arg(args, "output_dir")?)?;
                args["output_dir"] = Value::String(output.clone());
                (
                    serde_json::json!({
                        "kind": "recording_output",
                        "direction": "driver_to_local",
                        "canonical_output_directory": output,
                        "record_video": args.get("record_video").and_then(Value::as_bool).unwrap_or(false),
                    }),
                    "Allow Cua to write trajectory evidence to the exact local directory"
                        .to_owned(),
                )
            }
            "stop_recording" => {
                let state = self.recording.current_state();
                let Some(output_dir) = state.output_dir else {
                    // Stopping an already-stopped recorder is a side-effect-free
                    // no-op and must not manufacture an approval prompt.
                    return Ok(());
                };
                let output = canonical_proposed_path(&output_dir)?;
                (
                    serde_json::json!({
                        "kind": "recording_finalize",
                        "direction": "driver_to_local",
                        "canonical_output_directory": output,
                    }),
                    "Allow Cua to finalize the active recording in its exact local directory"
                        .to_owned(),
                )
            }
            "replay_trajectory" => {
                let source = canonical_existing_directory(required_path_arg(args, "dir")?)?;
                args["dir"] = Value::String(source.clone());
                (
                    serde_json::json!({
                        "kind": "trajectory_replay",
                        "direction": "local_to_driver",
                        "canonical_source_directory": source,
                    }),
                    "Allow Cua to read and replay actions from the exact trajectory directory"
                        .to_owned(),
                )
            }
            "install_ffmpeg" if args.get("confirm").and_then(Value::as_bool) == Some(true) => (
                serde_json::json!({
                    "kind": "dependency_install",
                    "dependency": "ffmpeg",
                    "direction": "network_to_system",
                }),
                "Allow Cua to install ffmpeg using the detected system package manager".to_owned(),
            ),
            "install_extension" if args.get("confirm").and_then(Value::as_bool) == Some(true) => (
                serde_json::json!({
                    "kind": "extension_install",
                    "extension": "perception",
                    "direction": "local_catalog_to_driver",
                }),
                "Allow Cua to install the reviewed perception extension into the Driver home"
                    .to_owned(),
            ),
            _ => {
                return Err(protected_scope_refusal(
                    "the file-transfer operation has no reviewed exact scope",
                ))
            }
        };

        // A directory the tool works inside is opened by child name, and a
        // link in it would carry a write or read past the manifest's
        // files.deny. Under a manifest with a deny list, attest where every
        // link in it leads. The directory is walked only once the manifest
        // admits it, and the walk stops at the first denied link target, so
        // a call the manifest refuses never enumerates a tree.
        // Finalizing an active recording is never refused by files.deny: the
        // directory was checked when the recording started, and refusing the
        // stop would leave capture running and writing there.
        let mut resource = resource;
        let finalizing = resource.get("kind").and_then(Value::as_str) == Some("recording_finalize");
        if let Some(manifest) = context.capability_manifest().filter(|manifest| {
            !finalizing
                && manifest.has_denied_paths()
                && manifest
                    .authorize_protected_resource("file_transfer_and_output", &resource)
                    .is_ok()
        }) {
            let directory = [
                "canonical_destination_root",
                "canonical_output_directory",
                "canonical_source_directory",
            ]
            .into_iter()
            .find_map(|key| resource.get(key).and_then(Value::as_str))
            .map(str::to_owned);
            if let Some(directory) = directory {
                resource["canonical_link_targets"] =
                    serde_json::json!(canonical_link_targets(Path::new(&directory), |target| {
                        manifest.path_touches_denied(target)
                    })?);
            }
        }
        self.protected_resource_grants
            .authorize(
                context,
                "file_transfer_and_output",
                crate::authorization::RiskClass::R3,
                identity,
                resource,
                &format!("{summary} using {tool_name}"),
                Duration::from_secs(30 * 60),
                Duration::from_secs(8 * 60 * 60),
            )
            .await
            .map_err(protected_consent_refusal)?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn authorize_attested_resource(
        &self,
        tool: &dyn Tool,
        adapter_id: &str,
        risk_class: crate::authorization::RiskClass,
        args: &Value,
        context: &crate::session_authorization::EffectiveAuthorizationContext,
        identity: &DispatchIdentity,
        human_summary: &str,
        idle_ttl: Duration,
        absolute_ttl: Duration,
    ) -> Result<Value, ToolResult> {
        if context.mode() == crate::authorization::PermissionMode::Unrestricted
            && context.capability_manifest().is_none()
        {
            return Ok(Value::Null);
        }
        let mut resource = tool
            .protected_resource_scope(adapter_id, args)
            .await
            .map_err(|error| protected_scope_error_refusal(&error))?
            .ok_or_else(|| {
                protected_scope_refusal(
                    "the concrete tool cannot attest an exact protected resource scope",
                )
            })?;
        if adapter_id == "process_control" {
            let driver_owned = identity
                .lifecycle()
                .zip(resource.pointer("/fingerprint/pid").and_then(Value::as_i64))
                .is_some_and(|(session, pid)| {
                    self.protected_resource_ownership
                        .is_driver_owned_pid(session, pid)
                });
            resource["driver_owned"] = Value::Bool(driver_owned);
        }
        self.protected_resource_grants
            .authorize(
                context,
                adapter_id,
                risk_class,
                identity,
                resource.clone(),
                human_summary,
                idle_ttl,
                absolute_ttl,
            )
            .await
            .map_err(protected_consent_refusal)?;
        Ok(resource)
    }

    async fn validate_attested_resource(
        &self,
        tool: &dyn Tool,
        adapter_id: &str,
        args: &Value,
        context: &crate::session_authorization::EffectiveAuthorizationContext,
        identity: &DispatchIdentity,
        approved_scope: &Value,
    ) -> Result<(), ToolResult> {
        if context.mode() == crate::authorization::PermissionMode::Unrestricted
            && context.capability_manifest().is_none()
        {
            return Ok(());
        }
        let mut validation_scope = approved_scope.clone();
        if adapter_id == "process_control" {
            if let Some(scope) = validation_scope.as_object_mut() {
                scope.remove("driver_owned");
            }
        }
        if let Err(error) = tool
            .validate_protected_resource_scope(adapter_id, args, &validation_scope)
            .await
        {
            // Any validation error revokes the grant, whatever code it carries:
            // a CDP timeout here still means the caller must re-bind, not wait.
            if let Some(grant) =
                self.protected_resource_grants
                    .revoke_resource(identity, adapter_id, approved_scope)
            {
                self.approval_broker.revoke(&grant).await;
            }
            return Err(protected_refusal(
                error.code.unwrap_or("protected_resource_scope_stale"),
                &error.message,
            ));
        }
        Ok(())
    }

    async fn authorize_driver_configuration(
        &self,
        tool: &dyn Tool,
        args: &Value,
        context: &crate::session_authorization::EffectiveAuthorizationContext,
        identity: &DispatchIdentity,
    ) -> Result<(), ToolResult> {
        if context.mode() == crate::authorization::PermissionMode::Unrestricted
            && context.capability_manifest().is_none()
        {
            return Ok(());
        }
        let properties = tool
            .def()
            .input_schema
            .get("properties")
            .and_then(Value::as_object)
            .ok_or_else(|| protected_scope_refusal("set_config has no reviewable input schema"))?;
        let object = args
            .as_object()
            .ok_or_else(|| protected_scope_refusal("set_config arguments must be an object"))?;
        for key in object.keys() {
            if key == "session" || key.starts_with('_') {
                continue;
            }
            if !properties.contains_key(key) {
                return Err(protected_scope_refusal(&format!(
                    "set_config field '{key}' is not present in the concrete tool schema"
                )));
            }
        }

        let mut exact = serde_json::Map::new();
        for (key, value) in object {
            if key == "session" || key.starts_with('_') {
                continue;
            }
            exact.insert(key.clone(), value.clone());
        }
        if exact.is_empty() {
            return Err(protected_scope_refusal(
                "set_config did not contain a reviewed configuration field",
            ));
        }
        let keys = exact.keys().cloned().collect::<Vec<_>>().join(", ");
        self.protected_resource_grants
            .authorize(
                context,
                "driver_configuration",
                crate::authorization::RiskClass::R2,
                identity,
                serde_json::json!({
                    "kind": "driver_configuration",
                    "exact_changes": exact,
                }),
                &format!("Allow Cua to change exact driver configuration field(s): {keys}"),
                Duration::from_secs(5 * 60),
                Duration::from_secs(30 * 60),
            )
            .await
            .map_err(protected_consent_refusal)?;
        Ok(())
    }
}

fn history_observation_resource(tool_name: &str) -> Option<(Value, &'static str)> {
    match tool_name {
        "history_status" => Some((
            serde_json::json!({"kind": "computer_history", "operation": "status"}),
            "Allow Cua to inspect Computer History status",
        )),
        "history_query" => Some((
            serde_json::json!({"kind": "computer_history", "operation": "query"}),
            "Allow Cua to read encrypted Computer History metadata",
        )),
        _ => None,
    }
}

#[cfg(test)]
mod history_observation_tests {
    use super::*;

    #[test]
    fn history_grants_are_display_independent_and_operation_specific() {
        let (status, _) = history_observation_resource("history_status").unwrap();
        let (query, _) = history_observation_resource("history_query").unwrap();
        assert_eq!(
            status,
            serde_json::json!({"kind":"computer_history","operation":"status"})
        );
        assert_eq!(
            query,
            serde_json::json!({"kind":"computer_history","operation":"query"})
        );
        assert_ne!(status, query);
        for resource in [status, query] {
            assert!(resource.get("width").is_none());
            assert!(resource.get("pid").is_none());
            assert!(resource.get("session").is_none());
            assert!(resource.get("since_sequence").is_none());
        }
    }
}

fn required_path_arg<'a>(args: &'a Value, key: &str) -> Result<&'a str, ToolResult> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| protected_scope_refusal(&format!("missing exact path field `{key}`")))
}

fn expanded_path(raw: &str) -> Result<PathBuf, ToolResult> {
    let path = if raw == "~" {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| protected_scope_refusal("the home directory is unavailable"))?
    } else if let Some(relative) = raw.strip_prefix("~/") {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| protected_scope_refusal("the home directory is unavailable"))?
            .join(relative)
    } else {
        PathBuf::from(raw)
    };
    if path.is_absolute() {
        Ok(path)
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .map_err(|_| protected_scope_refusal("the current directory is unavailable"))
    }
}

fn canonical_existing_directory(raw: &str) -> Result<String, ToolResult> {
    let path = expanded_path(raw)?;
    let metadata = std::fs::symlink_metadata(&path)
        .map_err(|_| protected_scope_refusal("the exact directory does not exist"))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(protected_scope_refusal(
            "the exact path must name a directory directly, not a link or file",
        ));
    }
    std::fs::canonicalize(path)
        .map(|path| path.to_string_lossy().into_owned())
        .map_err(|_| protected_scope_refusal("the exact directory could not be canonicalized"))
}

/// Where every symbolic link under `directory` resolves, for a capability
/// manifest to check against files.deny. A link to a directory is walked
/// too, so a link nested beyond it is found. A missing directory has none.
/// A broken link is refused, since a later create through it could land
/// anywhere.
/// `denied` names a target the manifest refuses: the walk records it and
/// stops there, since the call is refused whatever else the tree holds.
fn canonical_link_targets(
    directory: &Path,
    denied: impl Fn(&Path) -> bool,
) -> Result<Vec<String>, ToolResult> {
    let mut targets = Vec::new();
    if !directory.exists() {
        return Ok(targets);
    }
    let mut visited = std::collections::HashSet::new();
    let mut pending = vec![directory.to_path_buf()];
    while let Some(current) = pending.pop() {
        if !visited.insert(current.clone()) {
            continue;
        }
        let entries = std::fs::read_dir(&current).map_err(|_| {
            protected_scope_refusal("a directory in the exact scope could not be read")
        })?;
        for entry in entries {
            let entry = entry.map_err(|_| {
                protected_scope_refusal("a directory in the exact scope could not be read")
            })?;
            let file_type = entry.file_type().map_err(|_| {
                protected_scope_refusal("an entry in the exact scope could not be inspected")
            })?;
            if file_type.is_symlink() {
                let target = std::fs::canonicalize(entry.path()).map_err(|_| {
                    protected_scope_refusal("the exact directory contains a broken symbolic link")
                })?;
                if denied(&target) {
                    return Ok(vec![target.to_string_lossy().into_owned()]);
                }
                if target.is_dir() {
                    pending.push(target.clone());
                }
                targets.push(target.to_string_lossy().into_owned());
            } else if file_type.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    targets.sort();
    targets.dedup();
    Ok(targets)
}

fn canonical_upload_files(args: &Value) -> Result<Vec<String>, ToolResult> {
    let files = args
        .get("files")
        .and_then(Value::as_array)
        .filter(|files| !files.is_empty() && files.len() <= 32)
        .ok_or_else(|| protected_scope_refusal("files must contain between 1 and 32 paths"))?;
    files
        .iter()
        .map(|value| {
            let raw = value
                .as_str()
                .ok_or_else(|| protected_scope_refusal("every upload path must be a string"))?;
            let path = Path::new(raw);
            if !path.is_absolute() {
                return Err(protected_scope_refusal(
                    "every upload path must be absolute",
                ));
            }
            let metadata = std::fs::symlink_metadata(path)
                .map_err(|_| protected_scope_refusal("an exact upload path does not exist"))?;
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(protected_scope_refusal(
                    "upload paths must name regular files directly, not links or directories",
                ));
            }
            std::fs::canonicalize(path)
                .map(|path| path.to_string_lossy().into_owned())
                .map_err(|_| protected_scope_refusal("an upload path could not be canonicalized"))
        })
        .collect()
}

fn canonical_existing_file(raw: &str) -> Result<String, ToolResult> {
    let path = Path::new(raw);
    if !path.is_absolute() {
        return Err(protected_scope_refusal(
            "clipboard file paths must be absolute",
        ));
    }
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|_| protected_scope_refusal("the exact clipboard path does not exist"))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(protected_scope_refusal(
            "clipboard paths must name regular files directly, not links or directories",
        ));
    }
    std::fs::canonicalize(path)
        .map(|path| path.to_string_lossy().into_owned())
        .map_err(|_| protected_scope_refusal("the clipboard path could not be canonicalized"))
}

/// Resolve a not-yet-created output without creating it before approval.
///
/// The deepest existing ancestor is canonicalized first, so symlinked parents
/// are captured in the approved identity. Only normal path components may be
/// appended after that ancestor; lexical parent traversal never enters a
/// protected-resource digest. The caller replaces the raw argument with this
/// canonical path, so the tool writes exactly the approved location.
///
/// A deepest existing ancestor that is itself a symbolic link to a directory
/// (macOS `/tmp` -> `/private/tmp`) is resolved like any other symlinked
/// parent. A link to a non-directory is refused.
fn canonical_proposed_path(raw: &str) -> Result<String, ToolResult> {
    let path = expanded_path(raw)?;
    if path.exists() {
        return std::fs::canonicalize(path)
            .map(|path| path.to_string_lossy().into_owned())
            .map_err(|_| protected_scope_refusal("the exact path could not be canonicalized"));
    }

    let mut existing = path.as_path();
    let mut suffix = Vec::new();
    while !existing.exists() {
        match std::fs::symlink_metadata(existing) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(protected_scope_refusal(
                    "the output path contains a broken symbolic link",
                ))
            }
            Ok(_) => {
                return Err(protected_scope_refusal(
                    "the output path contains an unavailable filesystem entry",
                ))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotADirectory => {
                return Err(protected_scope_refusal(
                    "an ancestor of the output path is not a directory",
                ))
            }
            Err(_) => {
                return Err(protected_scope_refusal(
                    "the output path could not be inspected safely",
                ))
            }
        }
        let name = existing
            .file_name()
            .ok_or_else(|| protected_scope_refusal("the output path has no existing ancestor"))?;
        suffix.push(name.to_os_string());
        existing = existing
            .parent()
            .ok_or_else(|| protected_scope_refusal("the output path has no existing ancestor"))?;
    }
    // Follow a symlinked ancestor: `exists()` above already resolved it, and
    // `canonicalize` below records its target in the approved identity.
    let metadata = std::fs::metadata(existing)
        .map_err(|_| protected_scope_refusal("the output ancestor is unavailable"))?;
    if !metadata.is_dir() {
        return Err(protected_scope_refusal(
            "the output path's deepest existing ancestor is not a directory",
        ));
    }
    let mut canonical = std::fs::canonicalize(existing)
        .map_err(|_| protected_scope_refusal("the output ancestor could not be canonicalized"))?;
    for component in suffix.into_iter().rev() {
        let component_path = Path::new(&component);
        if !matches!(
            component_path.components().next(),
            Some(Component::Normal(_))
        ) || component_path.components().count() != 1
        {
            return Err(protected_scope_refusal(
                "the output path contains an unsafe component",
            ));
        }
        canonical.push(component);
    }
    Ok(canonical.to_string_lossy().into_owned())
}

/// Tools that drive shared native input or window state. Derived from the
/// contract's action-result vocabulary so a new native action tool cannot
/// skip the desktop lane. `bring_to_front` returns its own result shape but
/// still activates a window.
fn is_physical_desktop_action(tool: &str) -> bool {
    cua_driver_contract::is_desktop_action_result_tool(tool) || tool == "bring_to_front"
}

pub(crate) fn requires_desktop_coordination(
    tool: &str,
    args: &Value,
    independent_lane: bool,
) -> bool {
    if !is_physical_desktop_action(tool) {
        return false;
    }
    // Only an implementation-attested, exact-window background route can
    // leave the shared lane. Explicit desktop and foreground calls never do.
    let exact_background_window = args["pid"].as_u64().is_some_and(|pid| pid > 0)
        && args["window_id"].as_u64().is_some_and(|id| id > 0)
        && args["scope"] != "desktop"
        && args.pointer("/target/kind").and_then(Value::as_str) != Some("desktop")
        && args["delivery_mode"] != "foreground"
        && args["dispatch"] != "foreground";
    !(independent_lane && exact_background_window)
}

/// Bucket that owns the processes a call is allowed to terminate.
///
/// A call that declares a session keys its launches to that session, so
/// concurrent agents sharing a runtime cannot kill each other's processes. A
/// sessionless call carries no such identity: bucketing its launches per
/// runtime scope keeps exactly the guarantee the refusal states — "launched
/// by this Cua runtime" — instead of recording no ownership at all, which
/// left a sessionless `launch_app` followed by `kill_app` permanently
/// refused in standard mode.
///
/// The bucket is namespaced like a session but named with a NUL, which no
/// namespaced public session label contains, so it cannot be selected by
/// passing a crafted `session` argument. Even a collision would only reach
/// processes this same runtime scope launched.
fn process_ownership_key(identity: &DispatchIdentity) -> String {
    match identity.lifecycle() {
        Some(session) => session.to_owned(),
        None => format!("{}\u{0}anonymous-launch", identity.runtime().prefix()),
    }
}

/// Turn the public arguments of an authorized call into the arguments its
/// platform tool receives: the call's identity, and the other facts trusted
/// evidence and the context prove.
fn platform_args(
    args: &mut Value,
    identity: &DispatchIdentity,
    context: &crate::session_authorization::EffectiveAuthorizationContext,
    evidence: &TrustedInvocationEvidence,
) {
    evidence.apply_runtime_args(args);
    identity.stamp(args);
    if let (Some(arguments), Some(idle_ttl)) =
        (args.as_object_mut(), context.lifecycle_idle_ttl_override())
    {
        let idle_ttl_ms = idle_ttl.as_millis().min(u64::MAX as u128) as u64;
        arguments.insert(
            "_session_idle_ttl_ms".to_owned(),
            Value::Number(idle_ttl_ms.into()),
        );
    }
}

fn session_requiring_tool(tool_name: &str) -> bool {
    !matches!(
        tool_name,
        "check_permissions"
            | "health_report"
            | "get_guide"
            | "get_session"
            | "list_sessions"
            | "end_session"
    )
}

fn session_selecting_tool(tool_name: &str) -> bool {
    session_requiring_tool(tool_name)
        || matches!(tool_name, "get_session" | "list_sessions" | "end_session")
}

fn publish_action_result(result: &mut ToolResult) -> Result<(), String> {
    let action = result
        .action_record
        .as_ref()
        .ok_or_else(|| "successful action omitted its internal execution record".to_owned())?;
    let mut public = action
        .public_result()
        .map_err(|error| format!("invalid internal execution record: {error:?}"))?;
    lead_text_with_effect(&mut result.content, public.effect);
    // Some MCP clients (Claude Code among them) hand the model only
    // `structuredContent` when it is present and drop the text blocks. The
    // producer's text is the only place the resolved points, the element hit,
    // popups, focus outcome and follow-up calls are spelled out, so the
    // closed contract carries it as `summary`.
    public.summary = result.content.iter().find_map(|content| match content {
        Content::Text { text, .. } if !text.trim().is_empty() => Some(text.clone()),
        _ => None,
    });
    public
        .validate_invariants()
        .map_err(|error| format!("invalid public projection: {error}"))?;
    let structured =
        serde_json::to_value(public).map_err(|error| format!("projection failed: {error}"))?;
    // The breaking contract narrows machine-readable structured content. Keep
    // the outer ToolResult text/images intact for human diagnostics, refusal
    // messages, recording/replay, and clients that intentionally degrade to
    // raw content.
    result.structured_content = Some(structured);
    Ok(())
}

/// Platform tools open their text with a success glyph once input is
/// delivered, before the dispatch seam knows whether anything changed. A
/// text-only client reads that glyph as a confirmed outcome (#4723), so a
/// result whose `effect` is not `confirmed` swaps it for words saying what is
/// known.
fn lead_text_with_effect(content: &mut [Content], effect: cua_driver_contract::ActionEffect) {
    use cua_driver_contract::ActionEffect;
    const SUCCESS_GLYPH: &str = "✅";
    let lead = match effect {
        ActionEffect::Confirmed => return,
        ActionEffect::Unverifiable => "Sent, effect not verified:",
        ActionEffect::SuspectedNoop => "Sent, but probably had no effect:",
        ActionEffect::Partial => "Partly done:",
        ActionEffect::Refused => "Refused:",
    };
    for content in content {
        if let Content::Text { text, .. } = content {
            if let Some(rest) = text.strip_prefix(SUCCESS_GLYPH) {
                *text = format!("{lead} {}", rest.trim_start());
            }
        }
    }
}

fn restore_public_runtime_result(result: &mut ToolResult, runtime_prefix: &str) {
    for content in &mut result.content {
        if let Content::Text { text, .. } = content {
            *text = text.replace(runtime_prefix, "");
        }
    }
    let mut key_collision = false;
    if let Some(structured) = result.structured_content.as_mut() {
        key_collision = restore_public_runtime_value(structured, runtime_prefix);
    }
    if key_collision {
        *result = ToolResult::error(
            "internal runtime namespace restoration produced a duplicate output key",
        )
        .with_structured(serde_json::json!({
            "code": "runtime_output_key_collision",
        }));
    }
}

fn restore_public_runtime_value(value: &mut Value, runtime_prefix: &str) -> bool {
    match value {
        Value::String(text) => {
            *text = text.replace(runtime_prefix, "");
            false
        }
        Value::Array(values) => {
            let mut collision = false;
            for value in values {
                collision |= restore_public_runtime_value(value, runtime_prefix);
            }
            collision
        }
        Value::Object(values) => {
            let original = std::mem::take(values);
            let mut collision = false;
            for (key, mut value) in original {
                collision |= restore_public_runtime_value(&mut value, runtime_prefix);
                collision |= values
                    .insert(key.replace(runtime_prefix, ""), value)
                    .is_some();
            }
            collision
        }
        _ => false,
    }
}

#[cfg(test)]
mod runtime_isolation_tests {
    use super::{
        canonical_proposed_path, platform_args, publish_action_result,
        restore_public_runtime_result, DesktopCall, DesktopLane, DesktopLease, InputAdmission,
        Lane, LaneState, TrustedInvocationEvidence, DISPATCH_RUNTIME_SCOPE,
    };
    use crate::{
        authorization::PermissionMode,
        consent::{ConsentAction, ConsentRequest, ProtectedConsentProvider, ProviderDecision},
        protocol::{Content, ToolResult},
        session_authorization::{SessionAuthorizationRegistry, SessionModeCeiling},
    };
    #[cfg(feature = "yaml")]
    use std::io::Write;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    };
    use std::time::Duration;

    fn standard_context() -> Arc<crate::session_authorization::EffectiveAuthorizationContext> {
        let ceiling = SessionModeCeiling::for_trusted_sessions(
            [PermissionMode::Standard],
            false,
            Duration::from_secs(60),
            Duration::from_secs(30),
        )
        .unwrap();
        SessionAuthorizationRegistry::with_ceiling(ceiling)
            .compatibility_context(PermissionMode::Standard, None)
            .unwrap()
    }

    fn unrestricted_context() -> Arc<crate::session_authorization::EffectiveAuthorizationContext> {
        let ceiling = SessionModeCeiling::for_trusted_sessions(
            [PermissionMode::Unrestricted],
            true,
            Duration::from_secs(60),
            Duration::from_secs(30),
        )
        .unwrap();
        SessionAuthorizationRegistry::with_ceiling(ceiling)
            .compatibility_context(PermissionMode::Unrestricted, None)
            .unwrap()
    }

    #[cfg(feature = "yaml")]
    fn bounded_context(
        manifest_source: &str,
    ) -> Arc<crate::session_authorization::EffectiveAuthorizationContext> {
        manifest_context(PermissionMode::Bounded, manifest_source)
    }

    #[cfg(feature = "yaml")]
    fn manifest_context(
        mode: PermissionMode,
        manifest_source: &str,
    ) -> Arc<crate::session_authorization::EffectiveAuthorizationContext> {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(manifest_source.as_bytes()).unwrap();
        let manifest = Arc::new(
            crate::session_manifest::load_manifest(file.path())
                .expect("test bounded manifest loads"),
        );
        let ceiling = SessionModeCeiling::for_trusted_sessions(
            [mode],
            mode == PermissionMode::Unrestricted,
            Duration::from_secs(60),
            Duration::from_secs(30),
        )
        .unwrap();
        SessionAuthorizationRegistry::with_ceiling(ceiling)
            .compatibility_context(mode, Some(manifest))
            .unwrap()
    }

    struct ReplayProbe {
        hits: Arc<AtomicUsize>,
        def: super::ToolDef,
    }

    struct ObservationProbe {
        hits: Arc<AtomicUsize>,
        def: super::ToolDef,
    }

    struct ArgumentProbe {
        hits: Arc<AtomicUsize>,
        last_args: Arc<Mutex<Option<serde_json::Value>>>,
        def: super::ToolDef,
    }

    /// Records the post-action wait each invocation runs under.
    struct WaitProbe {
        seen: Arc<Mutex<Vec<crate::post_action_wait::PostActionWait>>>,
        def: super::ToolDef,
    }

    #[async_trait::async_trait]
    impl super::Tool for WaitProbe {
        fn def(&self) -> &super::ToolDef {
            &self.def
        }

        async fn invoke(&self, _args: serde_json::Value) -> crate::protocol::ToolResult {
            self.seen
                .lock()
                .unwrap()
                .push(crate::post_action_wait::current());
            crate::protocol::ToolResult::text("input delivered")
        }
    }

    struct AttestedProbe {
        hits: Arc<AtomicUsize>,
        scope: serde_json::Value,
        stale_before_dispatch: bool,
        def: super::ToolDef,
    }

    #[async_trait::async_trait]
    impl super::Tool for AttestedProbe {
        fn def(&self) -> &super::ToolDef {
            &self.def
        }

        async fn protected_resource_scope(
            &self,
            _adapter_id: &str,
            _args: &serde_json::Value,
        ) -> Result<Option<serde_json::Value>, super::ProtectedResourceScopeError> {
            Ok(Some(self.scope.clone()))
        }

        async fn validate_protected_resource_scope(
            &self,
            _adapter_id: &str,
            _args: &serde_json::Value,
            approved_scope: &serde_json::Value,
        ) -> Result<(), super::ProtectedResourceScopeError> {
            if self.stale_before_dispatch {
                return Err("synthetic process identity changed".into());
            }
            if *approved_scope == self.scope {
                Ok(())
            } else {
                Err("synthetic scope mismatch".into())
            }
        }

        async fn invoke(&self, args: serde_json::Value) -> crate::protocol::ToolResult {
            self.hits.fetch_add(1, Ordering::SeqCst);
            let result = crate::protocol::ToolResult::text("attested operation ran");
            // Like the real producers, a browser action attaches its own record.
            if self.def.name.starts_with("browser_") {
                let record = crate::browser::action_outcome::BrowserAction::pointer(&args)
                    .unverifiable(crate::action_record::ActualDelivery::Background)
                    .build()
                    .expect("probe record");
                return result.with_action_record(record);
            }
            result
        }
    }

    #[async_trait::async_trait]
    impl super::Tool for ArgumentProbe {
        fn def(&self) -> &super::ToolDef {
            &self.def
        }

        async fn invoke(&self, args: serde_json::Value) -> crate::protocol::ToolResult {
            self.hits.fetch_add(1, Ordering::SeqCst);
            self.last_args.lock().unwrap().replace(args.clone());
            let result = crate::protocol::ToolResult::text("file operation ran")
                .with_structured(serde_json::json!({"received": args}));
            // Like the real producers, a move_cursor attaches its own record.
            if self.def.name == "move_cursor" {
                return result.with_action_record(
                    crate::action_record::ActionExecutionRecord::cursor_move(
                        crate::action_record::ActionTransport::MacosCgEventHid,
                        &args,
                    ),
                );
            }
            result
        }
    }

    #[async_trait::async_trait]
    impl super::Tool for ObservationProbe {
        fn def(&self) -> &super::ToolDef {
            &self.def
        }

        async fn invoke(&self, args: serde_json::Value) -> crate::protocol::ToolResult {
            self.hits.fetch_add(1, Ordering::SeqCst);
            crate::protocol::ToolResult::text("private state").with_structured(serde_json::json!({
                "pid": args["pid"].as_u64().unwrap_or(42),
                "window_id": args["window_id"].as_u64().unwrap_or(7),
                "snapshot_id": "synthetic-snapshot", "elements": []
            }))
        }
    }

    struct StringScopeProbe {
        def: super::ToolDef,
    }

    #[async_trait::async_trait]
    impl super::Tool for StringScopeProbe {
        fn def(&self) -> &super::ToolDef {
            &self.def
        }

        async fn protected_resource_scope(
            &self,
            _adapter_id: &str,
            _args: &serde_json::Value,
        ) -> Result<Option<serde_json::Value>, super::ProtectedResourceScopeError> {
            Err("synthetic scope lookup failed".into())
        }

        async fn invoke(&self, _args: serde_json::Value) -> crate::protocol::ToolResult {
            crate::protocol::ToolResult::text("must not run")
        }
    }

    struct AcceptingProvider {
        requests: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl ProtectedConsentProvider for AcceptingProvider {
        fn provider_id(&self) -> &'static str {
            "test.observation-provider"
        }

        async fn request_consent(
            &self,
            request: &ConsentRequest,
        ) -> Result<ProviderDecision, String> {
            self.requests.fetch_add(1, Ordering::SeqCst);
            Ok(ProviderDecision {
                action: ConsentAction::Accept,
                request_digest: request.request_digest.clone(),
            })
        }
    }

    /// Accepts each prompt only when the test releases it.
    struct GatedProvider {
        gate: tokio::sync::Semaphore,
        requests: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl ProtectedConsentProvider for GatedProvider {
        fn provider_id(&self) -> &'static str {
            "test.gated-provider"
        }

        async fn request_consent(
            &self,
            request: &ConsentRequest,
        ) -> Result<ProviderDecision, String> {
            self.requests.fetch_add(1, Ordering::SeqCst);
            self.gate.acquire().await.unwrap().forget();
            Ok(ProviderDecision {
                action: ConsentAction::Accept,
                request_digest: request.request_digest.clone(),
            })
        }
    }

    fn observation_registry(
        provider: Option<Arc<dyn ProtectedConsentProvider>>,
        hits: Arc<AtomicUsize>,
    ) -> Arc<super::ToolRegistry> {
        observation_registry_for("get_window_state", provider, hits)
    }

    fn observation_registry_for(
        name: &str,
        provider: Option<Arc<dyn ProtectedConsentProvider>>,
        hits: Arc<AtomicUsize>,
    ) -> Arc<super::ToolRegistry> {
        let mut registry = super::ToolRegistry::new_with_protected_consent_provider(provider);
        registry.register(Box::new(ObservationProbe {
            hits,
            def: super::ToolDef {
                name: name.to_owned(),
                description: "test observation".into(),
                input_schema: serde_json::json!({"type": "object"}),
                read_only: true,
                destructive: false,
                idempotent: true,
                open_world: false,
            },
        }));
        Arc::new(registry)
    }

    fn input_registry(
        provider: Option<Arc<dyn ProtectedConsentProvider>>,
        hits: Arc<AtomicUsize>,
    ) -> Arc<super::ToolRegistry> {
        let mut registry = super::ToolRegistry::new_with_protected_consent_provider(provider);
        registry.register(Box::new(ObservationProbe {
            hits,
            def: super::ToolDef {
                name: "click".into(),
                description: "test input".into(),
                input_schema: serde_json::json!({"type": "object"}),
                read_only: false,
                destructive: false,
                idempotent: false,
                open_world: false,
            },
        }));
        Arc::new(registry)
    }

    fn file_registry(
        provider: Option<Arc<dyn ProtectedConsentProvider>>,
        hits: Arc<AtomicUsize>,
        last_args: Arc<Mutex<Option<serde_json::Value>>>,
    ) -> Arc<super::ToolRegistry> {
        let mut registry = super::ToolRegistry::new_with_protected_consent_provider(provider);
        registry.register(Box::new(ArgumentProbe {
            hits,
            last_args,
            def: super::ToolDef {
                name: "browser_set_input_files".into(),
                description: "test file transfer".into(),
                input_schema: serde_json::json!({"type": "object"}),
                read_only: false,
                destructive: false,
                idempotent: false,
                open_world: true,
            },
        }));
        Arc::new(registry)
    }

    // Use the same canonical spelling as manifest loading, including Windows'
    // drive and extended-length prefix. This is an identity fixture only.
    fn fixture_executable() -> String {
        std::env::current_exe()
            .unwrap()
            .canonicalize()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned()
    }

    fn attested_registry(
        name: &str,
        provider: Option<Arc<dyn ProtectedConsentProvider>>,
        hits: Arc<AtomicUsize>,
        stale_before_dispatch: bool,
    ) -> Arc<super::ToolRegistry> {
        let mut registry = super::ToolRegistry::new_with_protected_consent_provider(provider);
        let scope = match name {
            "kill_app" => serde_json::json!({
                "kind": "process_instance",
                "fingerprint": {
                    "pid": 424242,
                    "start_time": 7,
                    "executable": fixture_executable()
                }
            }),
            "get_window_state" => serde_json::json!({
                "kind": "window",
                "pid": 424242,
                "window_id": 7,
                "fingerprint": {
                    "pid": 424242,
                    "start_time": 7,
                    "executable": fixture_executable()
                }
            }),
            _ => serde_json::json!({
                "kind": "synthetic_attested_resource",
                "identity": "exact-1",
            }),
        };
        registry.register(Box::new(AttestedProbe {
            hits,
            scope,
            stale_before_dispatch,
            def: super::ToolDef {
                name: name.to_owned(),
                description: "test attested protected resource".into(),
                input_schema: serde_json::json!({"type": "object"}),
                read_only: false,
                destructive: name == "kill_app",
                idempotent: false,
                open_world: name.starts_with("browser_"),
            },
        }));
        Arc::new(registry)
    }

    fn argument_registry(
        name: &str,
        provider: Option<Arc<dyn ProtectedConsentProvider>>,
        hits: Arc<AtomicUsize>,
    ) -> Arc<super::ToolRegistry> {
        let mut registry = super::ToolRegistry::new_with_protected_consent_provider(provider);
        let input_schema = if name == "set_config" {
            serde_json::json!({
                "type": "object",
                "properties": {
                    "key": {"type": "string"},
                    "value": {},
                    "max_image_dimension": {"type": "integer"}
                },
                "additionalProperties": false
            })
        } else if name == "check_permissions" {
            serde_json::json!({
                "type": "object", "properties": {"prompt": {"type": "boolean"}},
                "additionalProperties": false
            })
        } else {
            serde_json::json!({"type": "object"})
        };
        registry.register(Box::new(ArgumentProbe {
            hits,
            last_args: Arc::new(Mutex::new(None)),
            def: super::ToolDef {
                name: name.to_owned(),
                description: "test typed operation".into(),
                input_schema,
                read_only: false,
                destructive: false,
                idempotent: false,
                open_world: name == "page",
            },
        }));
        Arc::new(registry)
    }

    #[async_trait::async_trait]
    impl super::Tool for ReplayProbe {
        fn def(&self) -> &super::ToolDef {
            &self.def
        }

        async fn invoke(&self, _args: serde_json::Value) -> crate::protocol::ToolResult {
            self.hits.fetch_add(1, Ordering::SeqCst);
            crate::protocol::ToolResult::text("probe ran")
        }
    }

    fn replay_registry(hits: Arc<AtomicUsize>) -> Arc<super::ToolRegistry> {
        let mut registry = super::ToolRegistry::new();
        registry.register(Box::new(ReplayProbe {
            hits,
            def: super::ToolDef {
                name: "probe".into(),
                description: "runtime-local replay probe".into(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "additionalProperties": false,
                }),
                read_only: false,
                destructive: false,
                idempotent: true,
                open_world: false,
            },
        }));
        registry.register_recording_tools();
        let registry = Arc::new(registry);
        registry.init_self_weak();
        registry
    }

    fn recording_scope_registry(hits: Arc<AtomicUsize>) -> Arc<super::ToolRegistry> {
        let mut registry = super::ToolRegistry::new();
        registry.register(Box::new(ReplayProbe {
            hits,
            def: super::ToolDef {
                name: "probe".into(),
                description: "runtime-local recording-scope probe".into(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": { "session": { "type": "string" } },
                }),
                read_only: false,
                destructive: false,
                idempotent: true,
                open_world: false,
            },
        }));
        registry.register_recording_tools();
        registry.register_session_tools();
        let registry = Arc::new(registry);
        registry.init_self_weak();
        registry
    }

    #[tokio::test]
    async fn recording_keeps_only_the_owning_session_and_never_lifecycle_calls() {
        let registry = recording_scope_registry(Arc::new(AtomicUsize::new(0)));
        let context = unrestricted_context();
        let output = tempfile::tempdir().expect("temp dir");

        let started = registry
            .invoke_with_context(
                "start_recording",
                serde_json::json!({
                    "output_dir": output.path(),
                    "record_video": false,
                    "session": "owner",
                }),
                context.clone(),
            )
            .await;
        assert_ne!(started.is_error, Some(true), "{started:?}");

        for (tool, session) in [
            ("probe", "other"),
            ("end_session", "other"),
            ("end_session", "owner-lifecycle"),
        ] {
            let result = registry
                .invoke_with_context(
                    tool,
                    serde_json::json!({ "session": session }),
                    context.clone(),
                )
                .await;
            assert_ne!(result.is_error, Some(true), "{tool} {session}: {result:?}");
        }

        let owned = registry
            .invoke_with_context(
                "probe",
                serde_json::json!({ "session": "owner" }),
                context.clone(),
            )
            .await;
        assert_ne!(owned.is_error, Some(true), "{owned:?}");
        registry
            .invoke_with_context("stop_recording", serde_json::json!({}), context)
            .await;

        let action: serde_json::Value = serde_json::from_slice(
            &std::fs::read(output.path().join("turn-00001").join("action.json"))
                .expect("the owning session's action is turn-00001"),
        )
        .expect("parse action.json");
        assert_eq!(action["tool"], "probe");
        assert_eq!(action["arguments"]["session"], "owner");
        assert!(
            !output.path().join("turn-00002").exists(),
            "foreign and lifecycle calls must not leave turn folders"
        );
    }

    #[tokio::test]
    async fn replay_dispatches_only_through_the_owning_registry() {
        let hits_a = Arc::new(AtomicUsize::new(0));
        let hits_b = Arc::new(AtomicUsize::new(0));
        let registry_a = replay_registry(hits_a.clone());
        let registry_b = replay_registry(hits_b.clone());
        let context_b = unrestricted_context();
        let trajectory = tempfile::tempdir().unwrap();
        let turn = trajectory.path().join("turn-00001");
        std::fs::create_dir(&turn).unwrap();
        std::fs::write(
            turn.join("action.json"),
            serde_json::json!({"tool": "probe", "arguments": {}}).to_string(),
        )
        .unwrap();

        let result = registry_b
            .invoke_with_context(
                "replay_trajectory",
                serde_json::json!({"dir": trajectory.path(), "delay_ms": 0}),
                context_b,
            )
            .await;
        assert_ne!(result.is_error, Some(true));
        assert_eq!(result.structured_content.unwrap()["succeeded"], 1);
        assert_eq!(hits_a.load(Ordering::SeqCst), 0);
        assert_eq!(hits_b.load(Ordering::SeqCst), 1);

        drop(registry_a);
        drop(registry_b);
    }

    #[cfg(feature = "yaml")]
    #[tokio::test]
    async fn replay_refuses_a_denied_turn_under_an_allowed_trajectory() {
        let trajectory = tempfile::tempdir().unwrap();
        for turn in ["turn-00001", "turn-00002"] {
            let turn = trajectory.path().join(turn);
            std::fs::create_dir(&turn).unwrap();
            std::fs::write(
                turn.join("action.json"),
                serde_json::json!({"tool": "probe", "arguments": {}}).to_string(),
            )
            .unwrap();
        }
        let manifest = |deny: &std::path::Path| {
            format!(
                r#"
version: 3
allow:
  tools: [replay_trajectory]
resources:
  files:
    read:
      - dir: {dir}
        recursive: true
    deny: [{deny}]
"#,
                dir = serde_json::to_string(&trajectory.path().to_string_lossy()).unwrap(),
                deny = serde_json::to_string(&deny.to_string_lossy()).unwrap(),
            )
        };

        let hits = Arc::new(AtomicUsize::new(0));
        let registry = replay_registry(hits.clone());
        let denied = registry
            .invoke_with_context(
                "replay_trajectory",
                serde_json::json!({"dir": trajectory.path(), "delay_ms": 0}),
                manifest_context(
                    PermissionMode::Unrestricted,
                    &manifest(&trajectory.path().join("turn-00002").join("action.json")),
                ),
            )
            .await;
        assert_eq!(denied.is_error, Some(true), "{denied:?}");
        assert_eq!(
            denied
                .structured_content
                .as_ref()
                .and_then(|value| value.pointer("/refusal/code"))
                .and_then(serde_json::Value::as_str),
            Some("bounded_resource_outside_manifest"),
            "{denied:?}"
        );
        assert!(denied
            .structured_content
            .as_ref()
            .and_then(|value| value.pointer("/refusal/message"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(|message| message.contains("files.deny")));
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // The same trajectory passes the manifest when the deny names
        // elsewhere. Later adapters may still need a host this test lacks.
        let elsewhere = tempfile::tempdir().unwrap();
        let allowed = registry
            .invoke_with_context(
                "replay_trajectory",
                serde_json::json!({"dir": trajectory.path(), "delay_ms": 0}),
                manifest_context(PermissionMode::Unrestricted, &manifest(elsewhere.path())),
            )
            .await;
        assert_ne!(
            allowed
                .structured_content
                .as_ref()
                .and_then(|value| value.pointer("/refusal/code"))
                .and_then(serde_json::Value::as_str),
            Some("bounded_resource_outside_manifest"),
            "{allowed:?}"
        );
    }

    #[cfg(all(feature = "yaml", unix))]
    #[tokio::test]
    async fn replay_refuses_a_directory_whose_link_leads_into_a_denied_path() {
        let trajectory = tempfile::tempdir().unwrap();
        let denied = tempfile::tempdir().unwrap();
        std::fs::write(denied.path().join("secret.txt"), "secret").unwrap();
        let turn = trajectory.path().join("turn-00001");
        std::fs::create_dir(&turn).unwrap();
        std::fs::write(
            turn.join("action.json"),
            serde_json::json!({"tool": "probe", "arguments": {}}).to_string(),
        )
        .unwrap();
        std::os::unix::fs::symlink(denied.path().join("secret.txt"), turn.join("notes.txt"))
            .unwrap();
        let manifest = format!(
            r#"
version: 3
allow:
  tools: [replay_trajectory]
resources:
  files:
    read:
      - dir: {dir}
        recursive: true
    deny: [{deny}]
"#,
            dir = serde_json::to_string(&trajectory.path().to_string_lossy()).unwrap(),
            deny = serde_json::to_string(&denied.path().to_string_lossy()).unwrap(),
        );

        let hits = Arc::new(AtomicUsize::new(0));
        let registry = replay_registry(hits.clone());
        let refused = registry
            .invoke_with_context(
                "replay_trajectory",
                serde_json::json!({"dir": trajectory.path(), "delay_ms": 0}),
                manifest_context(PermissionMode::Unrestricted, &manifest),
            )
            .await;
        assert_eq!(
            refused
                .structured_content
                .as_ref()
                .and_then(|value| value.pointer("/refusal/code"))
                .and_then(serde_json::Value::as_str),
            Some("bounded_resource_outside_manifest"),
            "{refused:?}"
        );
        assert!(refused
            .structured_content
            .as_ref()
            .and_then(|value| value.pointer("/refusal/message"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(|message| message.contains("files.deny")));
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // A link nested beyond a directory link is found too.
        std::fs::remove_file(turn.join("notes.txt")).unwrap();
        let alias = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(denied.path().join("secret.txt"), alias.path().join("deep"))
            .unwrap();
        std::os::unix::fs::symlink(alias.path(), turn.join("alias")).unwrap();
        let nested = registry
            .invoke_with_context(
                "replay_trajectory",
                serde_json::json!({"dir": trajectory.path(), "delay_ms": 0}),
                manifest_context(PermissionMode::Unrestricted, &manifest),
            )
            .await;
        assert_eq!(
            nested
                .structured_content
                .as_ref()
                .and_then(|value| value.pointer("/refusal/code"))
                .and_then(serde_json::Value::as_str),
            Some("bounded_resource_outside_manifest"),
            "{nested:?}"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // A directory outside the grant is refused by the manifest before it
        // is walked: its broken link never turns into a scan error.
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path().join("gone"), outside.path().join("broken"))
            .unwrap();
        let ungranted = registry
            .invoke_with_context(
                "replay_trajectory",
                serde_json::json!({"dir": outside.path(), "delay_ms": 0}),
                manifest_context(PermissionMode::Unrestricted, &manifest),
            )
            .await;
        assert_eq!(
            ungranted
                .structured_content
                .as_ref()
                .and_then(|value| value.pointer("/refusal/code"))
                .and_then(serde_json::Value::as_str),
            Some("bounded_resource_outside_manifest"),
            "{ungranted:?}"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    #[cfg(all(feature = "yaml", unix))]
    #[tokio::test]
    async fn stop_recording_stops_capture_when_the_output_moves_into_a_denied_path() {
        let registry = recording_scope_registry(Arc::new(AtomicUsize::new(0)));
        let output = tempfile::tempdir().unwrap();
        // The denied tree is a sibling under the same writable root, so only
        // files.deny, not the write grant, could refuse the stop.
        let denied = output.path().join("secret");
        std::fs::create_dir(&denied).unwrap();
        let context = manifest_context(
            PermissionMode::Unrestricted,
            &format!(
                r#"
version: 3
allow:
  tools: [start_recording, stop_recording]
resources:
  files:
    write:
      - dir: {dir}
        recursive: true
    deny: [{deny}]
"#,
                dir = serde_json::to_string(&output.path().to_string_lossy()).unwrap(),
                deny = serde_json::to_string(&denied.as_path().to_string_lossy()).unwrap(),
            ),
        );
        let started = registry
            .invoke_with_context(
                "start_recording",
                serde_json::json!({
                    "output_dir": output.path().join("run"),
                    "record_video": false,
                    "session": "owner",
                }),
                context.clone(),
            )
            .await;
        assert_ne!(started.is_error, Some(true), "{started:?}");

        // During the recording, its directory is replaced by a link into the
        // denied tree, and a broken link appears.
        let run = output.path().join("run");
        std::fs::create_dir_all(&run).unwrap();
        std::fs::remove_dir_all(&run).unwrap();
        std::os::unix::fs::symlink(denied.as_path(), &run).unwrap();
        std::os::unix::fs::symlink(
            denied.as_path().join("gone"),
            denied.as_path().join("broken"),
        )
        .unwrap();
        let stopped = registry
            .invoke_with_context("stop_recording", serde_json::json!({}), context)
            .await;
        assert!(
            stopped
                .structured_content
                .as_ref()
                .and_then(|value| value.pointer("/refusal"))
                .is_none(),
            "{stopped:?}"
        );
        assert!(
            !registry.recording.current_state().enabled,
            "capture must be off after stop_recording"
        );
    }

    #[tokio::test]
    async fn standard_observation_runs_without_a_protected_host() {
        let hits = Arc::new(AtomicUsize::new(0));
        let registry = observation_registry(None, hits.clone());
        let result = registry
            .invoke_with_context(
                "get_window_state",
                serde_json::json!({"pid": 42, "window_id": 7, "session": "review"}),
                standard_context(),
            )
            .await;

        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_ne!(result.is_error, Some(true));
    }

    #[tokio::test]
    async fn standard_history_requires_an_explicit_protected_host_grant() {
        let denied_hits = Arc::new(AtomicUsize::new(0));
        let denied_registry = observation_registry_for("history_query", None, denied_hits.clone());
        let denied = denied_registry
            .invoke_with_context(
                "history_query",
                serde_json::json!({"session": "review"}),
                standard_context(),
            )
            .await;
        assert_eq!(denied_hits.load(Ordering::SeqCst), 0);
        assert_eq!(
            denied
                .structured_content
                .as_ref()
                .and_then(|value| value.pointer("/refusal/code"))
                .and_then(serde_json::Value::as_str),
            Some("authorization_required")
        );

        let provider = Arc::new(AcceptingProvider {
            requests: AtomicUsize::new(0),
        });
        let allowed_hits = Arc::new(AtomicUsize::new(0));
        let allowed_registry = observation_registry_for(
            "history_query",
            Some(provider.clone()),
            allowed_hits.clone(),
        );
        let allowed = allowed_registry
            .invoke_with_context(
                "history_query",
                serde_json::json!({"session": "review"}),
                standard_context(),
            )
            .await;
        assert_ne!(allowed.is_error, Some(true));
        assert_eq!(allowed_hits.load(Ordering::SeqCst), 1);
        assert_eq!(provider.requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_call_queued_for_consent_when_its_session_ends_never_prompts() {
        let provider = Arc::new(GatedProvider {
            gate: tokio::sync::Semaphore::new(0),
            requests: AtomicUsize::new(0),
        });
        let hits = Arc::new(AtomicUsize::new(0));
        let mut registry =
            super::ToolRegistry::new_with_protected_consent_provider(Some(provider.clone()));
        registry.register(Box::new(ObservationProbe {
            hits: hits.clone(),
            def: super::ToolDef {
                name: "history_query".into(),
                description: "test history".into(),
                input_schema: serde_json::json!({"type": "object"}),
                read_only: true,
                destructive: false,
                idempotent: true,
                open_world: false,
            },
        }));
        registry.register(Box::new(crate::session_tools::StartSessionTool));
        registry.register(Box::new(crate::session_tools::EndSessionTool));
        let registry = Arc::new(registry);
        let context = standard_context();
        let call = |name: &'static str| {
            let registry = registry.clone();
            let context = context.clone();
            async move {
                registry
                    .invoke_with_context(name, serde_json::json!({"session": "queued"}), context)
                    .await
            }
        };

        assert_ne!(call("start_session").await.is_error, Some(true));
        let asking = tokio::spawn(call("history_query"));
        while provider.requests.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        // Let the second call be admitted and queue behind the open prompt.
        let queued = tokio::spawn(call("history_query"));
        for _ in 0..200 {
            tokio::task::yield_now().await;
        }
        call("end_session").await;
        provider.gate.add_permits(1);
        let refusal_code = |result: &ToolResult| {
            result
                .structured_content
                .as_ref()
                .and_then(|value| value.pointer("/refusal/code"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        };
        assert_eq!(
            refusal_code(&asking.await.unwrap()).as_deref(),
            Some("authorization_canceled")
        );
        let queued = tokio::time::timeout(Duration::from_secs(10), queued)
            .await
            .expect("the queued call is canceled without a prompt")
            .unwrap();
        // Refused at consent, not at admission: it was waiting for its turn.
        assert_eq!(
            refusal_code(&queued).as_deref(),
            Some("authorization_canceled")
        );
        assert_eq!(provider.requests.load(Ordering::SeqCst), 1);
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        assert!(crate::session::is_session_ended(
            &context.runtime_session_key("queued")
        ));
    }

    #[tokio::test]
    async fn a_closed_transports_late_call_on_its_label_gets_no_restart_hint() {
        let hits = Arc::new(AtomicUsize::new(0));
        let registry = observation_registry(None, hits.clone());
        let context = standard_context();
        let call = || {
            let mut args = serde_json::json!({
                "session": "late",
                "_transport_session_id": "closed-transport",
                "pid": 42,
                "window_id": 7,
            });
            let evidence = TrustedInvocationEvidence::extract_from_adapter_args(&mut args);
            registry.invoke_with_context_and_evidence(
                "get_window_state",
                args,
                context.clone(),
                evidence,
            )
        };
        assert_ne!(call().await.is_error, Some(true));
        assert_eq!(
            crate::session::end_sessions_for_owner(
                &context.runtime_session_key("closed-transport"),
                crate::session::SessionEndReason::ProcessExit,
            ),
            1
        );

        let late = call().await;
        let refusal = &late.structured_content.as_ref().unwrap()["refusal"];
        assert_eq!(refusal["code"], "session_unavailable");
        assert_eq!(
            refusal["message"],
            "session is not available to this transport"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        crate::session::forget_ended_sessions_with_prefix(&format!(
            "__cua_runtime_{}:",
            context.runtime_scope_key()
        ));
    }

    #[tokio::test]
    async fn a_closed_transports_unnamed_session_stays_ended_for_a_label_naming_it() {
        let hits = Arc::new(AtomicUsize::new(0));
        let registry = observation_registry(None, hits.clone());
        let context = standard_context();
        let call = |transport: &str, session: Option<&str>| {
            let mut args = serde_json::json!({
                "_transport_session_id": transport,
                "pid": 42,
                "window_id": 7,
            });
            if let Some(session) = session {
                args["session"] = serde_json::json!(session);
            }
            let evidence = TrustedInvocationEvidence::extract_from_adapter_args(&mut args);
            registry.invoke_with_context_and_evidence(
                "get_window_state",
                args,
                context.clone(),
                evidence,
            )
        };
        // The transport's call without a label runs on its unnamed session,
        // whose private id is the one a `session` label of the same text gets.
        assert_ne!(call("closed-unnamed", None).await.is_error, Some(true));
        let unnamed = context.runtime_session_key("closed-unnamed");
        assert_eq!(
            crate::session::end_sessions_for_owner(
                &unnamed,
                crate::session::SessionEndReason::ProcessExit,
            ),
            1
        );
        crate::session::age_closed_transport_past_grace(&unnamed);
        crate::session::forget_released_tombstones();

        let late = call("other-transport", Some("closed-unnamed")).await;
        assert_eq!(
            late.structured_content.as_ref().unwrap()["refusal"]["code"],
            "session_ended"
        );
        assert!(crate::session::is_session_ended(&unnamed));
        assert!(crate::capture_scope::get_session(&unnamed).is_none());
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        crate::session::forget_ended_sessions_with_prefix(&format!(
            "__cua_runtime_{}:",
            context.runtime_scope_key()
        ));
    }

    #[tokio::test]
    async fn a_grant_approved_after_end_session_does_not_reach_the_next_episode() {
        let provider = Arc::new(GatedProvider {
            gate: tokio::sync::Semaphore::new(0),
            requests: AtomicUsize::new(0),
        });
        let hits = Arc::new(AtomicUsize::new(0));
        let mut registry =
            super::ToolRegistry::new_with_protected_consent_provider(Some(provider.clone()));
        registry.register(Box::new(ObservationProbe {
            hits: hits.clone(),
            def: super::ToolDef {
                name: "history_query".into(),
                description: "test history".into(),
                input_schema: serde_json::json!({"type": "object"}),
                read_only: true,
                destructive: false,
                idempotent: true,
                open_world: false,
            },
        }));
        registry.register(Box::new(crate::session_tools::StartSessionTool));
        registry.register(Box::new(crate::session_tools::EndSessionTool));
        let registry = Arc::new(registry);
        let context = standard_context();
        let call = |name: &'static str| {
            let registry = registry.clone();
            let context = context.clone();
            async move {
                registry
                    .invoke_with_context(name, serde_json::json!({"session": "b2"}), context)
                    .await
            }
        };

        assert_ne!(call("start_session").await.is_error, Some(true));
        let pending = tokio::spawn(call("history_query"));
        while provider.requests.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        // The session ends while the person decides, then they approve.
        call("end_session").await;
        provider.gate.add_permits(1);
        assert_eq!(pending.await.unwrap().is_error, Some(true));
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // The label's next episode is asked again.
        assert_ne!(call("start_session").await.is_error, Some(true));
        provider.gate.add_permits(1);
        assert_ne!(call("history_query").await.is_error, Some(true));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(provider.requests.load(Ordering::SeqCst), 2);
        assert_ne!(call("end_session").await.is_error, Some(true));
    }

    #[cfg(feature = "yaml")]
    #[tokio::test]
    async fn bounded_history_requires_the_matching_operation_resource() {
        for (operations, expected_allowed) in
            [(["status"].as_slice(), false), (["query"].as_slice(), true)]
        {
            let hits = Arc::new(AtomicUsize::new(0));
            let registry = observation_registry_for("history_query", None, hits.clone());
            let operations = operations
                .iter()
                .map(|operation| format!("      - {operation}"))
                .collect::<Vec<_>>()
                .join("\n");
            let context = bounded_context(&format!(
                "version: 3\nexpires_after: 1h\nidle_timeout: 30m\nresources:\n  computer_history:\n    operations:\n{operations}\nallow:\n  tools: [history_query]\n"
            ));
            let result = registry
                .invoke_with_context(
                    "history_query",
                    serde_json::json!({"session": "review"}),
                    context,
                )
                .await;
            assert_eq!(result.is_error != Some(true), expected_allowed);
            assert_eq!(hits.load(Ordering::SeqCst), usize::from(expected_allowed));
        }
    }

    #[cfg(feature = "yaml")]
    #[tokio::test]
    async fn manifest_launch_reaches_the_platform_only_for_launchable_apps() {
        const MANIFEST: &str = "version: 3\nexpires_after: 1h\nidle_timeout: 30m\nresources:\n  apps:\n    - bundle_id: com.apple.TextEdit\n      launch: true\n    - bundle_id: com.apple.Preview\n      launch: false\nallow:\n  tools: [launch_app]\n";
        // A loaded manifest narrows every mode, so the launch grant applies to
        // standard and unrestricted runtimes as well as bounded ones.
        for mode in [
            PermissionMode::Bounded,
            PermissionMode::Standard,
            PermissionMode::Unrestricted,
        ] {
            for (bundle_id, expected_allowed) in [
                ("com.apple.TextEdit", true),
                ("com.apple.Preview", false),
                ("com.apple.calculator", false),
            ] {
                let hits = Arc::new(AtomicUsize::new(0));
                let registry = observation_registry_for("launch_app", None, hits.clone());
                let context = manifest_context(mode, MANIFEST);
                let result = registry
                    .invoke_with_context(
                        "launch_app",
                        serde_json::json!({"bundle_id": bundle_id, "session": "review"}),
                        context,
                    )
                    .await;
                assert_eq!(
                    hits.load(Ordering::SeqCst),
                    usize::from(expected_allowed),
                    "{mode:?} {bundle_id}"
                );
                if expected_allowed {
                    assert_ne!(result.is_error, Some(true));
                } else {
                    let structured = result.structured_content.unwrap();
                    assert_eq!(structured["refusal"]["code"], "permission_denied");
                    let expected = format!(
                        "Permission denied: launch_app bundle_id '{bundle_id}' {}",
                        "is outside the capability manifest"
                    );
                    assert_eq!(structured["refusal"]["message"], expected, "{mode:?}");
                }
            }
        }
    }

    #[cfg(feature = "yaml")]
    #[tokio::test]
    async fn bounded_observation_uses_only_the_manifest_without_a_protected_host() {
        let hits = Arc::new(AtomicUsize::new(0));
        let registry = attested_registry("get_window_state", None, hits.clone(), false);
        let context = bounded_context(&format!(
            r#"
version: 2
mode: bounded
expires_after: 1h
idle_timeout: 30m
allow:
  tools: [get_window_state]
resources:
  apps:
    - executable: {executable}
      launch: false
      windows: all
      terminate: deny
"#,
            executable = serde_json::to_string(&fixture_executable()).unwrap()
        ));
        let result = registry
            .invoke_with_context(
                "get_window_state",
                serde_json::json!({"pid": 42, "window_id": 7, "session": "review"}),
                context,
            )
            .await;

        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_ne!(result.is_error, Some(true));
    }

    /// A `list_apps` stand-in: a shared window host with no identity and the
    /// packaged app it hosts.
    struct HostedAppsProbe;

    #[async_trait::async_trait]
    impl super::Tool for HostedAppsProbe {
        fn def(&self) -> &super::ToolDef {
            static DEF: std::sync::OnceLock<super::ToolDef> = std::sync::OnceLock::new();
            DEF.get_or_init(|| super::ToolDef {
                name: "list_apps".into(),
                description: "test app list".into(),
                input_schema: serde_json::json!({"type": "object"}),
                read_only: true,
                destructive: false,
                idempotent: true,
                open_world: false,
            })
        }

        async fn invoke(&self, _args: serde_json::Value) -> crate::protocol::ToolResult {
            crate::protocol::ToolResult::text("apps").with_structured(serde_json::json!({
                "apps": [
                    {"pid": 100, "bundle_id": null, "launch_path": null},
                    {"pid": 200, "bundle_id": "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"},
                ]
            }))
        }
    }

    #[cfg(feature = "yaml")]
    #[tokio::test]
    async fn bounded_window_grant_matches_the_app_its_shared_host_frames() {
        const MANIFEST: &str = r#"
version: 3
expires_after: 1h
idle_timeout: 30m
allow:
  tools: [get_window_state]
resources:
  apps:
    - bundle_id: Microsoft.WindowsCalculator_8wekyb3d8bbwe!App
      launch: false
      windows: all
"#;
        for (resolves_host, frame, expected_allowed) in
            [(false, 7, false), (true, 7, true), (true, 8, false)]
        {
            let hits = Arc::new(AtomicUsize::new(0));
            let mut registry = super::ToolRegistry::new();
            registry.register(Box::new(ObservationProbe {
                hits: hits.clone(),
                def: super::ToolDef {
                    name: "get_window_state".into(),
                    description: "test observation".into(),
                    input_schema: serde_json::json!({"type": "object"}),
                    read_only: true,
                    destructive: false,
                    idempotent: true,
                    open_world: false,
                },
            }));
            registry.register(Box::new(HostedAppsProbe));
            if resolves_host {
                // Host pid 100's frame 7 hosts app pid 200; its frame 8 hosts
                // nothing the platform can attribute.
                registry.set_window_identity_resolver(Arc::new(|pid, window_id| {
                    (pid == 100 && window_id == 7).then_some(200)
                }));
            }
            let result = registry
                .invoke_with_context(
                    "get_window_state",
                    serde_json::json!({"pid": 100, "window_id": frame, "session": "review"}),
                    bounded_context(MANIFEST),
                )
                .await;

            assert_eq!(
                result.is_error != Some(true),
                expected_allowed,
                "resolver {resolves_host}, frame {frame}: {result:?}"
            );
            assert_eq!(hits.load(Ordering::SeqCst), usize::from(expected_allowed));
        }
    }

    /// A `list_windows` or `list_apps` stand-in with a fixed desktop: TextEdit
    /// (pid 100) with two windows, Preview (pid 200) with one, a window with
    /// no owning process, and Notes installed but not running.
    struct DesktopListingProbe {
        def: super::ToolDef,
    }

    impl DesktopListingProbe {
        fn new(name: &str) -> Self {
            Self {
                def: super::ToolDef {
                    name: name.to_owned(),
                    description: "test desktop listing".into(),
                    input_schema: serde_json::json!({"type": "object"}),
                    read_only: true,
                    destructive: false,
                    idempotent: true,
                    open_world: false,
                },
            }
        }
    }

    #[async_trait::async_trait]
    impl super::Tool for DesktopListingProbe {
        fn def(&self) -> &super::ToolDef {
            &self.def
        }

        async fn invoke(&self, args: serde_json::Value) -> crate::protocol::ToolResult {
            let window = |window_id: u64, pid: Option<u32>, app: &str, title: &str, z: i64| {
                serde_json::json!({
                    "window_id": window_id,
                    "pid": pid,
                    "app_name": app,
                    "title": title,
                    "bounds": {"x": 0.0, "y": 0.0, "width": 10.0, "height": 10.0},
                    "is_on_screen": true,
                    "z_index": z,
                })
            };
            if self.def.name == "list_apps" {
                return crate::protocol::ToolResult::text(
                    "Found 3 app(s): TextEdit, Preview, Notes",
                )
                // Linux and Windows also send a legacy `processes` alias of
                // every running app, and Linux nests each app's windows.
                .with_structured(serde_json::json!({"apps": [
                    {"pid": 100, "name": "TextEdit", "bundle_id": "com.apple.TextEdit",
                     "running": true, "active": true,
                     "windows": [window(11, Some(100), "TextEdit", "Draft", 3)]},
                    {"pid": 200, "name": "Preview", "bundle_id": "com.apple.Preview",
                     "running": true, "active": false,
                     "windows": [window(21, Some(200), "Preview", "Secret.pdf", 2)]},
                    {"pid": 0, "name": "Notes", "bundle_id": "com.apple.Notes",
                     "running": false, "active": false},
                ], "processes": [
                    {"pid": 100, "name": "TextEdit"},
                    {"pid": 200, "name": "Preview"},
                ], "future_alias": ["Preview"]}));
            }
            let mut windows = vec![
                window(11, Some(100), "TextEdit", "Draft", 3),
                window(21, Some(200), "Preview", "Secret.pdf", 2),
                window(12, Some(100), "TextEdit", "", 1),
                window(31, None, "Window Server", "Hidden", 0),
            ];
            if let Some(pid) = args.get("pid").and_then(serde_json::Value::as_i64) {
                windows.retain(|window| window["pid"].as_i64() == Some(pid));
            }
            crate::protocol::ToolResult::text(
                "Found 4 window(s): Draft, Secret.pdf, (no title), Hidden",
            )
            .with_structured(serde_json::json!({"windows": windows}))
        }
    }

    #[cfg(feature = "yaml")]
    #[tokio::test]
    async fn manifest_without_display_narrows_listings_to_its_applications() {
        const APPS: &str = "resources:\n  apps:\n    - bundle_id: com.apple.TextEdit\n      launch: false\n      windows: all\n    - bundle_id: com.apple.Notes\n      launch: false\n      windows: all\n";
        let manifest = format!(
            "version: 3\nexpires_after: 1h\nidle_timeout: 30m\nallow:\n  tools: [list_windows, list_apps]\n{APPS}"
        );
        // A loaded manifest narrows every mode.
        for mode in [
            PermissionMode::Bounded,
            PermissionMode::Standard,
            PermissionMode::Unrestricted,
        ] {
            let mut registry = super::ToolRegistry::new();
            registry.register(Box::new(DesktopListingProbe::new("list_windows")));
            registry.register(Box::new(DesktopListingProbe::new("list_apps")));
            let registry = Arc::new(registry);

            let windows = registry
                .invoke_with_context(
                    "list_windows",
                    serde_json::json!({"session": "review"}),
                    manifest_context(mode, &manifest),
                )
                .await;
            assert_ne!(windows.is_error, Some(true), "{mode:?}: {windows:?}");
            let structured = windows.structured_content.clone().unwrap();
            assert_eq!(structured["filtered_by_manifest"], true);
            // Only TextEdit's windows survive, restacked without the gap
            // Preview's window left.
            let kept: Vec<_> = structured["windows"]
                .as_array()
                .unwrap()
                .iter()
                .map(|window| (window["window_id"].clone(), window["z_index"].clone()))
                .collect();
            assert_eq!(
                kept,
                [
                    (serde_json::json!(11), serde_json::json!(1)),
                    (serde_json::json!(12), serde_json::json!(0)),
                ],
                "{mode:?}"
            );
            let text = format!("{:?}", windows.content);
            assert!(text.contains("Found 2 window(s)"), "{mode:?}: {text}");
            for leaked in ["Preview", "Secret.pdf", "Hidden", "Found 4"] {
                assert!(!text.contains(leaked), "{mode:?} leaked {leaked}: {text}");
                assert!(
                    !structured.to_string().contains(leaked),
                    "{mode:?} leaked {leaked}: {structured}"
                );
            }

            let apps = registry
                .invoke_with_context(
                    "list_apps",
                    serde_json::json!({"session": "review"}),
                    manifest_context(mode, &manifest),
                )
                .await;
            assert_ne!(apps.is_error, Some(true), "{mode:?}: {apps:?}");
            let structured = apps.structured_content.clone().unwrap();
            assert_eq!(structured["filtered_by_manifest"], true);
            let names: Vec<_> = structured["apps"]
                .as_array()
                .unwrap()
                .iter()
                .map(|app| app["name"].as_str().unwrap().to_owned())
                .collect();
            assert_eq!(names, ["TextEdit", "Notes"], "{mode:?}");
            assert_eq!(
                structured["processes"],
                serde_json::json!([{"pid": 100, "name": "TextEdit"}]),
                "{mode:?}"
            );
            assert_eq!(
                structured["apps"][0]["windows"],
                serde_json::json!([{
                    "window_id": 11,
                    "pid": 100,
                    "app_name": "TextEdit",
                    "title": "Draft",
                    "bounds": {"x": 0.0, "y": 0.0, "width": 10.0, "height": 10.0},
                    "is_on_screen": true,
                    "z_index": 0,
                }]),
                "{mode:?}"
            );
            let serialized = structured.to_string();
            for leaked in ["Preview", "Secret.pdf", "future_alias"] {
                assert!(
                    !serialized.contains(leaked),
                    "{mode:?} leaked {leaked}: {serialized}"
                );
            }
            let text = format!("{:?}", apps.content);
            assert!(text.contains("Found 2 app(s)"), "{mode:?}: {text}");
            assert!(!text.contains("Preview"), "{mode:?}: {text}");

            // A pid-scoped listing keeps its exact per-process check.
            let scoped = registry
                .invoke_with_context(
                    "list_windows",
                    serde_json::json!({"pid": 100, "session": "review"}),
                    manifest_context(mode, &manifest),
                )
                .await;
            assert_ne!(scoped.is_error, Some(true), "{mode:?}: {scoped:?}");
            let scoped = scoped.structured_content.unwrap();
            assert!(scoped.get("filtered_by_manifest").is_none());
            assert_eq!(scoped["windows"].as_array().unwrap().len(), 2);
            let refused = registry
                .invoke_with_context(
                    "list_windows",
                    serde_json::json!({"pid": 200, "session": "review"}),
                    manifest_context(mode, &manifest),
                )
                .await;
            assert_eq!(refused.is_error, Some(true), "{mode:?}");
            let refusal = refused.structured_content.unwrap();
            assert_eq!(
                refusal["refusal"]["code"], "bounded_resource_outside_manifest",
                "{mode:?}"
            );
            assert_eq!(
                refusal["refusal"]["message"],
                "protected resource is outside the capability manifest: desktop application pid 200 is outside the capability manifest",
                "{mode:?}"
            );
        }
    }

    #[cfg(feature = "yaml")]
    #[tokio::test]
    async fn capability_manifest_typed_resources_narrow_standard_and_unrestricted() {
        for mode in [PermissionMode::Standard, PermissionMode::Unrestricted] {
            let allowed_hits = Arc::new(AtomicUsize::new(0));
            let registry = attested_registry("get_window_state", None, allowed_hits.clone(), false);
            let allowed = manifest_context(
                mode,
                &format!(
                    r#"
version: 3
allow:
  tools: [get_window_state]
resources:
  apps:
    - executable: {executable}
      windows: all
"#,
                    executable = serde_json::to_string(&fixture_executable()).unwrap()
                ),
            );
            let result = registry
                .invoke_with_context(
                    "get_window_state",
                    serde_json::json!({"pid": 424242, "window_id": 7, "session": "review"}),
                    allowed,
                )
                .await;
            assert_ne!(result.is_error, Some(true), "{mode:?} in-scope call");
            assert_eq!(allowed_hits.load(Ordering::SeqCst), 1);

            let denied_hits = Arc::new(AtomicUsize::new(0));
            let registry = attested_registry("get_window_state", None, denied_hits.clone(), false);
            let denied = manifest_context(
                mode,
                &format!(
                    r#"
version: 3
allow:
  tools: [get_window_state]
resources:
  apps:
    - executable: {executable}
      windows: all
"#,
                    executable = serde_json::to_string(
                        &std::path::Path::new(&fixture_executable())
                            .with_file_name("another-application.exe")
                    )
                    .unwrap()
                ),
            );
            let result = registry
                .invoke_with_context(
                    "get_window_state",
                    serde_json::json!({"pid": 424242, "window_id": 7, "session": "review"}),
                    denied,
                )
                .await;
            assert_eq!(result.is_error, Some(true), "{mode:?} out-of-scope call");
            assert_eq!(denied_hits.load(Ordering::SeqCst), 0);
        }
    }

    #[cfg(feature = "yaml")]
    #[tokio::test]
    async fn capability_manifest_tools_narrow_standard_and_unrestricted() {
        for mode in [PermissionMode::Standard, PermissionMode::Unrestricted] {
            let hits = Arc::new(AtomicUsize::new(0));
            let registry = attested_registry("get_window_state", None, hits.clone(), false);
            let context = manifest_context(
                mode,
                r#"
version: 3
allow:
  tools: [click]
"#,
            );
            let result = registry
                .invoke_with_context(
                    "get_window_state",
                    serde_json::json!({"pid": 424242, "window_id": 7, "session": "review"}),
                    context,
                )
                .await;
            assert_eq!(result.is_error, Some(true), "{mode:?} undeclared tool");
            assert_eq!(hits.load(Ordering::SeqCst), 0);
        }
    }

    #[cfg(feature = "yaml")]
    #[tokio::test]
    async fn rejected_typed_resource_does_not_refresh_manifest_idle_lease() {
        let denied_hits = Arc::new(AtomicUsize::new(0));
        let allowed_hits = Arc::new(AtomicUsize::new(0));
        let mut registry = super::ToolRegistry::new();
        for (name, window_id, hits) in [
            ("get_desktop_state", 8_u64, denied_hits.clone()),
            ("get_window_state", 7_u64, allowed_hits.clone()),
        ] {
            registry.register(Box::new(AttestedProbe {
                hits,
                scope: serde_json::json!({
                    "kind": "window",
                    "pid": 42,
                    "window_id": window_id,
                }),
                stale_before_dispatch: false,
                def: super::ToolDef {
                    name: name.to_owned(),
                    description: "manifest idle lease probe".into(),
                    input_schema: serde_json::json!({"type": "object"}),
                    read_only: true,
                    destructive: false,
                    idempotent: true,
                    open_world: false,
                },
            }));
        }
        let context = manifest_context(
            PermissionMode::Standard,
            r#"
version: 3
expires_after: 1h
idle_timeout: 1s
allow:
  tools: [get_desktop_state, get_window_state]
resources:
  desktop:
    windows:
      - pid: 42
        window_id: 7
"#,
        );

        tokio::time::sleep(Duration::from_millis(650)).await;
        let denied = registry
            .invoke_with_context(
                "get_desktop_state",
                serde_json::json!({"session": "lease"}),
                context.clone(),
            )
            .await;
        assert_eq!(denied.is_error, Some(true));
        assert_eq!(denied_hits.load(Ordering::SeqCst), 0);

        tokio::time::sleep(Duration::from_millis(650)).await;
        let expired = registry
            .invoke_with_context(
                "get_window_state",
                serde_json::json!({"pid": 42, "window_id": 7, "session": "lease"}),
                context,
            )
            .await;
        assert_eq!(expired.is_error, Some(true));
        assert_eq!(allowed_hits.load(Ordering::SeqCst), 0);
        assert!(expired
            .content
            .iter()
            .any(|content| matches!(content, crate::protocol::Content::Text { text, .. } if text.contains("idle timeout"))));
    }

    #[tokio::test]
    async fn idle_reclaimed_sessions_recreate_and_ended_sessions_name_a_working_recovery() {
        let hits = Arc::new(AtomicUsize::new(0));
        let mut registry = super::ToolRegistry::new_with_protected_consent_provider(None);
        registry.register(Box::new(ObservationProbe {
            hits: hits.clone(),
            def: super::ToolDef {
                name: "get_window_state".into(),
                description: "test observation".into(),
                input_schema: serde_json::json!({"type": "object"}),
                read_only: true,
                destructive: false,
                idempotent: true,
                open_world: false,
            },
        }));
        registry.register(Box::new(crate::session_tools::StartSessionTool));
        registry.register(Box::new(crate::session_tools::EndSessionTool));
        let context = standard_context();
        let prefix = format!("__cua_runtime_{}:", context.runtime_scope_key());
        let call = |args: serde_json::Value| {
            let registry = &registry;
            let context = context.clone();
            async move {
                let mut args = args;
                args["pid"] = 42.into();
                args["window_id"] = 7.into();
                registry
                    .invoke_with_context("get_window_state", args, context)
                    .await
            }
        };
        let refusal = |result: &ToolResult| {
            let refusal = &result.structured_content.as_ref().unwrap()["refusal"];
            (
                refusal["code"].as_str().unwrap().to_owned(),
                refusal["message"].as_str().unwrap().to_owned(),
            )
        };

        assert_ne!(call(serde_json::json!({})).await.is_error, Some(true));
        assert_ne!(
            call(serde_json::json!({"session": "named"})).await.is_error,
            Some(true)
        );
        assert_eq!(
            crate::session::evict_idle_with_prefix(Duration::ZERO, &prefix).len(),
            2
        );

        // Both come back on their next ordinary call.
        assert_ne!(call(serde_json::json!({})).await.is_error, Some(true));
        assert_ne!(
            call(serde_json::json!({"session": "named"})).await.is_error,
            Some(true)
        );
        assert_eq!(hits.load(Ordering::SeqCst), 4);

        // A label ended with end_session stays refused, and the named
        // recovery works.
        let ended = registry
            .invoke_with_context(
                "end_session",
                serde_json::json!({"session": "named"}),
                context.clone(),
            )
            .await;
        assert_ne!(ended.is_error, Some(true), "{ended:?}");
        let named = call(serde_json::json!({"session": "named"})).await;
        assert_eq!(
            refusal(&named),
            (
                "session_ended".to_owned(),
                "session 'named' has ended; call start_session with session 'named' to start it again, or use a new session label".to_owned()
            )
        );
        let started = registry
            .invoke_with_context(
                "start_session",
                serde_json::json!({"session": "named"}),
                context.clone(),
            )
            .await;
        assert_ne!(started.is_error, Some(true), "{started:?}");
        assert_ne!(
            call(serde_json::json!({"session": "named"})).await.is_error,
            Some(true)
        );

        // An explicitly ended unnamed session names the unlabeled recovery.
        let ended = registry
            .invoke_with_context("end_session", serde_json::json!({}), context.clone())
            .await;
        assert_ne!(ended.is_error, Some(true), "{ended:?}");
        let unnamed = call(serde_json::json!({})).await;
        assert_eq!(
            refusal(&unnamed),
            (
                "session_ended".to_owned(),
                "this transport's unnamed session has ended; call start_session without a session label to start a new one".to_owned()
            )
        );
        let restarted = registry
            .invoke_with_context("start_session", serde_json::json!({}), context.clone())
            .await;
        assert_ne!(restarted.is_error, Some(true), "{restarted:?}");
        assert_ne!(call(serde_json::json!({})).await.is_error, Some(true));
        assert_eq!(hits.load(Ordering::SeqCst), 6);

        crate::session::revoke_sessions_with_prefix(&prefix);
        crate::session::forget_ended_sessions_with_prefix(&prefix);
    }

    #[tokio::test]
    async fn start_session_cannot_revive_an_episode_its_authorization_phase_denies() {
        let mut registry = super::ToolRegistry::new_with_protected_consent_provider(None);
        registry.register(Box::new(crate::session_tools::StartSessionTool));
        registry.register(Box::new(crate::session_tools::EndSessionTool));
        for (phase, code) in [
            ("idle_expired", "permission_denied"),
            ("expired", "permission_denied"),
            ("revoked", "authorization_revoked"),
        ] {
            let authorization = SessionAuthorizationRegistry::with_ceiling(
                SessionModeCeiling::for_trusted_sessions(
                    [PermissionMode::Standard],
                    false,
                    Duration::from_secs(60),
                    Duration::from_secs(30),
                )
                .unwrap(),
            );
            let (host, connection) = authorization.trusted_in_process_binding();
            let transport = format!("auth-clock-{phase}");
            let ttl = if phase == "expired" {
                Duration::from_millis(500)
            } else {
                Duration::from_secs(60)
            };
            authorization
                .bind_delegated_session(
                    &host,
                    &connection,
                    crate::session_authorization::DelegatedSessionRequest {
                        public_session: "auth-clock".to_owned(),
                        transport_session: transport.clone(),
                        mode: PermissionMode::Standard,
                        ttl,
                        idle_ttl: ttl.min(Duration::from_secs(30)),
                        capability_manifest: None,
                    },
                )
                .unwrap();
            let context = authorization
                .resolve_delegated(&connection, "auth-clock", &transport)
                .unwrap();
            let prefix = format!("__cua_runtime_{}:", context.runtime_scope_key());
            let session = context.runtime_session_key("auth-clock");
            let start = || {
                registry.invoke_with_context(
                    "start_session",
                    serde_json::json!({"session": "auth-clock"}),
                    context.clone(),
                )
            };

            let started = start().await;
            assert_ne!(started.is_error, Some(true), "{phase}: {started:?}");
            let ended = registry
                .invoke_with_context(
                    "end_session",
                    serde_json::json!({"session": "auth-clock"}),
                    context.clone(),
                )
                .await;
            assert_ne!(ended.is_error, Some(true), "{phase}: {ended:?}");
            assert!(crate::session::is_session_ended(&session));

            match phase {
                "idle_expired" => context.backdate_idle_for_test(Duration::from_secs(31)),
                "expired" => tokio::time::sleep(Duration::from_millis(600)).await,
                _ => assert!(authorization.revoke_connection(&connection)),
            }
            let revived = start().await;
            assert_eq!(revived.is_error, Some(true), "{phase}: {revived:?}");
            let refusal = &revived.structured_content.as_ref().unwrap()["refusal"];
            assert_eq!(refusal["code"], code, "{phase}");
            assert_eq!(refusal["authorization_phase"], phase);
            assert!(
                crate::session::is_session_ended(&session),
                "{phase}: a refused start_session must leave the episode ended"
            );

            crate::session::forget_ended_sessions_with_prefix(&prefix);
        }
    }

    #[tokio::test]
    async fn ended_session_and_runtime_suspend_latches_fail_closed_at_dispatch() {
        let ended_hits = Arc::new(AtomicUsize::new(0));
        let ended_registry = observation_registry(None, ended_hits.clone());
        let ended_context = standard_context();
        let ended_prefix = format!("__cua_runtime_{}:", ended_context.runtime_scope_key());
        let ended_runtime_session = ended_context.runtime_session_key("ended");
        crate::session::end_session(&ended_runtime_session);
        let ended = ended_registry
            .invoke_with_context(
                "get_window_state",
                serde_json::json!({"pid": 42, "window_id": 7, "session": "ended"}),
                ended_context,
            )
            .await;
        assert_eq!(ended_hits.load(Ordering::SeqCst), 0);
        assert_eq!(
            ended
                .structured_content
                .as_ref()
                .and_then(|value| value.pointer("/refusal/code"))
                .and_then(serde_json::Value::as_str),
            Some("session_ended")
        );

        let suspended_hits = Arc::new(AtomicUsize::new(0));
        let suspended_registry = observation_registry(None, suspended_hits.clone());
        let suspended_context = standard_context();
        let scope = suspended_context.runtime_scope_key();
        assert!(crate::session::suspend_runtime_scope(&scope));
        let suspended = suspended_registry
            .invoke_with_context(
                "get_window_state",
                serde_json::json!({"pid": 42, "window_id": 7, "session": "new-label"}),
                suspended_context,
            )
            .await;
        assert_eq!(suspended_hits.load(Ordering::SeqCst), 0);
        assert_eq!(
            suspended
                .structured_content
                .as_ref()
                .and_then(|value| value.pointer("/refusal/code"))
                .and_then(serde_json::Value::as_str),
            Some("authorization_suspended")
        );
        assert!(crate::session::forget_suspended_runtime_scope(&scope));
        crate::session::forget_ended_sessions_with_prefix(&ended_prefix);
    }

    #[tokio::test]
    async fn standard_observation_never_requests_per_window_grants() {
        let hits = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(AcceptingProvider {
            requests: AtomicUsize::new(0),
        });
        let registry = observation_registry(Some(provider.clone()), hits.clone());
        let context = standard_context();
        for window_id in [7, 7, 8] {
            let result = registry
                .invoke_with_context(
                    "get_window_state",
                    serde_json::json!({
                        "pid": 42,
                        "window_id": window_id,
                        "session": "review"
                    }),
                    context.clone(),
                )
                .await;
            assert_ne!(result.is_error, Some(true));
        }
        let display_wide = registry
            .invoke_with_context(
                "get_window_state",
                serde_json::json!({"session": "review"}),
                context,
            )
            .await;
        assert_ne!(
            display_wide.is_error,
            Some(true),
            "standard display-wide observation must not require get_screen_size"
        );

        assert_eq!(hits.load(Ordering::SeqCst), 4);
        assert_eq!(provider.requests.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn trajectory_only_recording_does_not_require_live_display_discovery() {
        let hits = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(AcceptingProvider {
            requests: AtomicUsize::new(0),
        });
        let mut registry =
            super::ToolRegistry::new_with_protected_consent_provider(Some(provider.clone()));
        registry.register(Box::new(ObservationProbe {
            hits: hits.clone(),
            def: super::ToolDef {
                name: "start_recording".into(),
                description: "test trajectory-only recording".into(),
                input_schema: serde_json::json!({"type": "object"}),
                read_only: false,
                destructive: false,
                idempotent: true,
                open_world: false,
            },
        }));

        let result = registry
            .invoke_with_context(
                "start_recording",
                serde_json::json!({
                    "output_dir": "/synthetic/recording",
                    "record_video": false,
                    "session": "recording"
                }),
                standard_context(),
            )
            .await;

        assert_ne!(result.is_error, Some(true));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            provider.requests.load(Ordering::SeqCst),
            0,
            "routine standard recording is promptless"
        );
    }

    #[tokio::test]
    async fn standard_desktop_input_is_promptless_across_delivery_modes() {
        let no_host_hits = Arc::new(AtomicUsize::new(0));
        let no_host = input_registry(None, no_host_hits.clone())
            .invoke_with_context(
                "click",
                serde_json::json!({
                    "pid": 42,
                    "window_id": 7,
                    "session": "control",
                    "x": 10,
                    "y": 20
                }),
                standard_context(),
            )
            .await;
        assert_eq!(no_host_hits.load(Ordering::SeqCst), 1);
        assert_ne!(no_host.is_error, Some(true));
        let display_wide_hits = Arc::new(AtomicUsize::new(0));
        let display_wide = input_registry(None, display_wide_hits.clone())
            .invoke_with_context(
                "click",
                serde_json::json!({
                    "session": "control",
                    "x": 10,
                    "y": 20
                }),
                standard_context(),
            )
            .await;
        assert_eq!(display_wide_hits.load(Ordering::SeqCst), 1);
        assert_ne!(
            display_wide.is_error,
            Some(true),
            "standard display-wide input must not require get_screen_size"
        );

        let hits = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(AcceptingProvider {
            requests: AtomicUsize::new(0),
        });
        let registry = input_registry(Some(provider.clone()), hits.clone());
        let context = standard_context();
        for delivery_mode in ["background", "background", "foreground"] {
            let result = registry
                .invoke_with_context(
                    "click",
                    serde_json::json!({
                        "pid": 42,
                        "window_id": 7,
                        "session": "control",
                        "delivery_mode": delivery_mode,
                        "x": 10,
                        "y": 20
                    }),
                    context.clone(),
                )
                .await;
            assert_ne!(result.is_error, Some(true));
        }
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        assert_eq!(provider.requests.load(Ordering::SeqCst), 0);
    }

    #[cfg(feature = "yaml")]
    #[tokio::test]
    async fn background_input_rechecks_manifest_before_every_adapter_dispatch() {
        // The adapter may retain a native connection after a successful call.
        // Reusing its public session label must not reuse resource authority.
        for mode in [
            PermissionMode::Standard,
            PermissionMode::Bounded,
            PermissionMode::Unrestricted,
        ] {
            let hits = Arc::new(AtomicUsize::new(0));
            let registry = input_registry(None, hits.clone());
            let context = manifest_context(
                mode,
                r#"
version: 3
expires_after: 1h
idle_timeout: 30m
allow:
  tools: [click]
resources:
  desktop:
    windows:
      - pid: 42
        window_id: 7
"#,
            );
            for (window, expected_calls) in [(7, 1), (8, 1), (7, 2), (9, 2)] {
                let result = registry.invoke_with_context("click", serde_json::json!({
                    "pid": 42, "window_id": window, "x": 10, "y": 20,
                    "delivery_mode": "background", "session": "persistent-native-connection",
                    "_session_id": "forged-authority", "_lane": 0,
                }), context.clone()).await;
                assert_eq!(
                    result.is_error == Some(true),
                    window != 7,
                    "{mode:?}: window {window}"
                );
                assert_eq!(
                    hits.load(Ordering::SeqCst),
                    expected_calls,
                    "denied input must never enter the adapter"
                );
            }
        }
    }

    #[tokio::test]
    async fn background_input_without_manifest_uses_existing_promptless_modes() {
        for context in [standard_context(), unrestricted_context()] {
            let hits = Arc::new(AtomicUsize::new(0));
            let registry = input_registry(None, hits.clone());
            for window in [7, 8] {
                let result = registry
                    .invoke_with_context(
                        "click",
                        serde_json::json!({
                            "pid": 42, "window_id": window, "x": 10, "y": 20,
                            "delivery_mode": "background", "session": "ordinary-desktop-input",
                        }),
                        context.clone(),
                    )
                    .await;
                assert_ne!(result.is_error, Some(true));
            }
            assert_eq!(hits.load(Ordering::SeqCst), 2);
        }
    }

    /// A trusted host relaying a human's input (a Cua Spaces viewer) marks
    /// the call human-origin: its session draws no agent cursor on any
    /// platform. A public caller cannot claim that origin.
    #[tokio::test]
    async fn trusted_human_origin_suppresses_the_agent_cursor_and_is_not_forgeable() {
        use crate::agent_cursor::{input_origin, overlay_suppressed, InputOrigin};
        let hits = Arc::new(AtomicUsize::new(0));
        let last_args = Arc::new(Mutex::new(None));
        let mut registry = super::ToolRegistry::new();
        registry.register(Box::new(ArgumentProbe {
            hits: hits.clone(),
            last_args: last_args.clone(),
            def: super::ToolDef {
                name: "click".into(),
                description: "test input".into(),
                input_schema: serde_json::json!({"type": "object"}),
                read_only: false,
                destructive: false,
                idempotent: false,
                open_world: false,
            },
        }));
        let registry = Arc::new(registry);
        let session_of = |args: &serde_json::Value| {
            args["_session_id"]
                .as_str()
                .expect("session key")
                .to_owned()
        };

        let result = registry
            .invoke_from_trusted_adapter(
                "click",
                serde_json::json!({"_session_id": "viewer-human-origin-1", "_input_origin": "human"}),
            )
            .await;
        assert_ne!(result.is_error, Some(true), "{result:?}");
        let received = last_args.lock().unwrap().clone().expect("arguments");
        let human = session_of(&received);
        assert!(human.ends_with("viewer-human-origin-1"));
        assert_eq!(input_origin(&human), InputOrigin::Human);
        assert!(overlay_suppressed(&human));

        // An agent's trusted session keeps its cursor.
        registry
            .invoke_from_trusted_adapter(
                "click",
                serde_json::json!({"_session_id": "agent-origin-run-1"}),
            )
            .await;
        let agent = session_of(&last_args.lock().unwrap().clone().unwrap());
        assert!(!overlay_suppressed(&agent));

        // A public caller's reserved argument is stripped, never honoured.
        registry
            .invoke(
                "click",
                serde_json::json!({"session": "forged-human-origin-1", "_input_origin": "human"}),
            )
            .await;
        let forged = last_args.lock().unwrap().clone().unwrap();
        assert!(forged.get("_input_origin").is_none());
        assert!(!overlay_suppressed(&session_of(&forged)));
        assert!(!overlay_suppressed(forged["session"].as_str().unwrap()));
        assert_eq!(hits.load(Ordering::SeqCst), 3);

        // Ending the session forgets its origin.
        crate::session::end_session(&human);
        assert!(!overlay_suppressed(&human));
    }

    /// Calls `click` through the registry it is registered in.
    struct NestedClickProbe {
        registry: Arc<std::sync::OnceLock<std::sync::Weak<super::ToolRegistry>>>,
        def: super::ToolDef,
    }

    #[async_trait::async_trait]
    impl super::Tool for NestedClickProbe {
        fn def(&self) -> &super::ToolDef {
            &self.def
        }

        async fn invoke(&self, _args: serde_json::Value) -> crate::protocol::ToolResult {
            let registry = self.registry.get().and_then(std::sync::Weak::upgrade);
            registry
                .expect("registry is alive")
                .invoke("click", serde_json::json!({}))
                .await
        }
    }

    #[tokio::test]
    async fn native_window_pixels_come_only_from_the_in_process_entry_points() {
        use crate::snapshot_store::NATIVE_WINDOW_PIXELS_ARG;
        let hits = Arc::new(AtomicUsize::new(0));
        let last_args = Arc::new(Mutex::new(None));
        let handle = Arc::new(std::sync::OnceLock::new());
        let def = |name: &str| super::ToolDef {
            name: name.into(),
            description: "test input".into(),
            input_schema: serde_json::json!({"type": "object"}),
            read_only: false,
            destructive: false,
            idempotent: false,
            open_world: false,
        };
        let mut registry = super::ToolRegistry::new();
        registry.register(Box::new(ArgumentProbe {
            hits: hits.clone(),
            last_args: last_args.clone(),
            def: def("click"),
        }));
        registry.register(Box::new(NestedClickProbe {
            registry: handle.clone(),
            // A read-only composite, so it holds no input lane while the
            // nested click runs.
            def: super::ToolDef {
                read_only: true,
                ..def("list_windows")
            },
        }));
        let registry = Arc::new(registry);
        handle.set(Arc::downgrade(&registry)).unwrap();
        let marked = |args: &Option<serde_json::Value>| {
            args.as_ref().expect("arguments")[NATIVE_WINDOW_PIXELS_ARG]
                == serde_json::Value::Bool(true)
        };
        let forged = serde_json::json!({ NATIVE_WINDOW_PIXELS_ARG: true });

        // A public or adapter caller cannot assert native pixels.
        registry.invoke("click", forged.clone()).await;
        assert!(!marked(&last_args.lock().unwrap()));
        registry
            .invoke_from_trusted_adapter("click", forged.clone())
            .await;
        assert!(!marked(&last_args.lock().unwrap()));

        // The in-process entry points do.
        registry
            .invoke_with_native_window_pixels("click", serde_json::json!({}))
            .await;
        assert!(marked(&last_args.lock().unwrap()));
        registry
            .invoke_from_trusted_adapter_with_native_window_pixels(
                "click",
                serde_json::json!({"_session_id": "native-pixels-viewer"}),
            )
            .await;
        let received = last_args.lock().unwrap().clone();
        assert!(marked(&received));
        assert!(received.unwrap()["_session_id"]
            .as_str()
            .unwrap()
            .ends_with("native-pixels-viewer"));

        // A nested call (replay) does not inherit the outer call's claim.
        // (The outer probe's result is not a list_windows payload; only the
        // nested click's arguments matter here.)
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            registry.invoke_with_native_window_pixels("list_windows", serde_json::json!({})),
        )
        .await
        .expect("the nested call completes");
        assert_eq!(hits.load(Ordering::SeqCst), 5);
        assert!(!marked(&last_args.lock().unwrap()));
    }

    /// #5617: a client that cannot hold a window id above 2^53 - 1 as a
    /// number passes the decimal string the boundary emitted; the tool sees
    /// the exact `u64`, whether the id is a top-level argument or sits in a
    /// typed `target`.
    #[tokio::test]
    async fn dispatch_turns_a_decimal_string_window_id_into_the_exact_integer() {
        const ID: u64 = 8_150_598_731_930_175_945;
        let hits = Arc::new(AtomicUsize::new(0));
        let last_args = Arc::new(Mutex::new(None));
        let mut registry = super::ToolRegistry::new();
        registry.register(Box::new(ArgumentProbe {
            hits: hits.clone(),
            last_args: last_args.clone(),
            def: super::ToolDef {
                name: "click".into(),
                description: "test input".into(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "pid": {"type": "integer"},
                        "window_id": {"type": "integer"},
                        "scope": {"type": "string"}
                    },
                    "additionalProperties": false
                }),
                read_only: false,
                destructive: false,
                idempotent: false,
                open_world: false,
            },
        }));
        let registry = Arc::new(registry);

        for args in [
            serde_json::json!({"pid": 7, "window_id": ID.to_string()}),
            serde_json::json!({"target": {"kind": "window", "pid": 7, "window_id": ID.to_string()}}),
        ] {
            let result = registry
                .invoke_with_context("click", args.clone(), standard_context())
                .await;
            assert_ne!(result.is_error, Some(true), "{args}: {result:?}");
            let received = last_args.lock().unwrap().take().expect("arguments");
            assert_eq!(received["window_id"].as_u64(), Some(ID), "{args}");
        }
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn dispatch_checks_argument_names_after_alias_normalization() {
        let hits = Arc::new(AtomicUsize::new(0));
        let last_args = Arc::new(Mutex::new(None));
        let mut registry = super::ToolRegistry::new();
        registry.register(Box::new(ArgumentProbe {
            hits: hits.clone(),
            last_args: last_args.clone(),
            def: super::ToolDef {
                name: "click".into(),
                description: "test input".into(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "delivery_mode": crate::tool_schema::delivery_mode_schema()
                    },
                    "additionalProperties": false
                }),
                read_only: false,
                destructive: false,
                idempotent: false,
                open_world: false,
            },
        }));
        let registry = Arc::new(registry);

        let result = registry
            .invoke_with_context(
                "click",
                serde_json::json!({"dispatch": "foreground", "session": "schema-test"}),
                standard_context(),
            )
            .await;

        assert_ne!(result.is_error, Some(true));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let received = last_args.lock().unwrap().clone().expect("arguments");
        assert_eq!(received["delivery_mode"], "foreground");
        assert!(received.get("dispatch").is_none());

        let result = registry
            .invoke_with_context(
                "click",
                serde_json::json!({"unknown": null}),
                standard_context(),
            )
            .await;
        assert_eq!(result.is_error, Some(true));
        assert_eq!(
            result.structured_content.unwrap()["refusal"]["code"],
            "invalid_arguments"
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "must refuse before invocation"
        );
    }

    #[tokio::test]
    async fn deprecated_tools_still_work_and_say_when_they_go() {
        // replay_trajectory refuses calls without a `dir` before it runs, so the
        // dispatch half of this test covers the tools that take no arguments.
        for entry in crate::deprecation::DEPRECATED_TOOLS
            .iter()
            .filter(|entry| entry.tool != "replay_trajectory")
        {
            let hits = Arc::new(AtomicUsize::new(0));
            let mut registry = super::ToolRegistry::new();
            registry.register(Box::new(ArgumentProbe {
                hits: hits.clone(),
                last_args: Arc::new(Mutex::new(None)),
                def: super::ToolDef {
                    name: entry.tool.into(),
                    description: "test tool".into(),
                    input_schema: serde_json::json!({"type": "object"}),
                    read_only: true,
                    destructive: false,
                    idempotent: true,
                    open_world: false,
                },
            }));
            let registry = Arc::new(registry);

            let result = registry
                .invoke_with_context(entry.tool, serde_json::json!({}), standard_context())
                .await;
            assert_ne!(result.is_error, Some(true), "{}: {result:?}", entry.tool);
            assert_eq!(
                hits.load(Ordering::SeqCst),
                1,
                "{} must still run",
                entry.tool
            );
            let notices = result
                .content
                .iter()
                .filter_map(|content| match content {
                    Content::Text { text, .. } => Some(text.as_str()),
                    _ => None,
                })
                .filter(|text| text.starts_with("Deprecated: "))
                .collect::<Vec<_>>();
            assert_eq!(notices, [entry.notice().as_str()], "{}", entry.tool);

            let listed = registry.tools_list();
            let listed = &listed["tools"][0];
            assert_eq!(listed["deprecated"]["removal_after"], "2026-11-26");
            assert!(listed["description"]
                .as_str()
                .unwrap()
                .starts_with("DEPRECATED, removed in the first release after 26 Nov 2026"));
        }

        let hits = Arc::new(AtomicUsize::new(0));
        let mut registry = super::ToolRegistry::new();
        registry.register(Box::new(ArgumentProbe {
            hits,
            last_args: Arc::new(Mutex::new(None)),
            def: super::ToolDef {
                name: "get_window_state".into(),
                description: "test tool".into(),
                input_schema: serde_json::json!({"type": "object"}),
                read_only: true,
                destructive: false,
                idempotent: true,
                open_world: false,
            },
        }));
        let registry = Arc::new(registry);
        let result = registry
            .invoke_with_context(
                "get_window_state",
                serde_json::json!({}),
                standard_context(),
            )
            .await;
        assert!(result.content.iter().all(|content| match content {
            Content::Text { text, .. } => !text.starts_with("Deprecated: "),
            _ => true,
        }));
        assert!(registry.tools_list()["tools"][0]
            .get("deprecated")
            .is_none());
    }

    #[tokio::test]
    async fn dispatch_resolves_type_text_chars_before_reading_the_wait() {
        use crate::post_action_wait::{PostActionWait, SKIP_SUPPORTED};
        use serde_json::json;
        if !SKIP_SUPPORTED {
            return;
        }
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut registry = super::ToolRegistry::new();
        registry.register(Box::new(WaitProbe {
            seen: seen.clone(),
            def: super::ToolDef {
                name: "type_text".into(),
                description: "test input".into(),
                input_schema: json!({"type": "object", "properties": {}, "additionalProperties": false}),
                read_only: false,
                destructive: false,
                idempotent: false,
                open_world: false,
            },
        }));
        let registry = Arc::new(registry);
        let ok = registry
            .invoke_with_context(
                "type_text_chars",
                json!({"post_action_wait": "none"}),
                standard_context(),
            )
            .await;
        assert_ne!(ok.is_error, Some(true), "{ok:?}");
        assert_eq!(seen.lock().unwrap().as_slice(), &[PostActionWait::None]);
        for value in [json!(null), json!("off")] {
            let r = registry
                .invoke_with_context(
                    "type_text_chars",
                    json!({"post_action_wait": value}),
                    standard_context(),
                )
                .await;
            assert_eq!(r.structured_content.unwrap()["code"], "invalid_arguments");
        }
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn dispatch_refuses_a_stale_ui_tree_revision_before_delivery() {
        use crate::ui_tree_revision::{record, UI_TREE_REVISION_ARG, UI_TREE_REVISION_TOOLS};
        use crate::window_state_view::ViewKey;
        use serde_json::json;
        let schema = json!({
            "type": "object",
            "properties": {"element_token": {"type": "string"}},
            "additionalProperties": false
        });
        for tool in UI_TREE_REVISION_TOOLS {
            let advertised = super::advertised_runtime_input_schema(tool, &schema);
            assert!(
                advertised["properties"].get(UI_TREE_REVISION_ARG).is_some(),
                "{tool}"
            );
        }

        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut registry = super::ToolRegistry::new();
        registry.register(Box::new(WaitProbe {
            seen: seen.clone(),
            def: super::ToolDef {
                name: "click".into(),
                description: "test input".into(),
                input_schema: schema,
                read_only: false,
                destructive: false,
                idempotent: false,
                open_world: false,
            },
        }));
        let registry = Arc::new(registry);
        let view = ViewKey {
            query: None,
            max_elements: 250,
            max_depth: None,
        };
        let planned = record(9301, 5, &view, Some("s0000d301"), "- [1] Button \"OK\"");
        let result = registry
            .invoke_with_context(
                "click",
                json!({"element_token": "s0000d301:1", "ui_tree_revision": planned}),
                standard_context(),
            )
            .await;
        assert_ne!(result.is_error, Some(true), "{result:?}");
        assert_eq!(seen.lock().unwrap().len(), 1);

        record(9301, 5, &view, Some("s0000d302"), "- [1] Button \"Done\"");
        let result = registry
            .invoke_with_context(
                "click",
                json!({"element_token": "s0000d301:1", "ui_tree_revision": planned}),
                standard_context(),
            )
            .await;
        assert_eq!(result.is_error, Some(true), "{result:?}");
        let structured = result.structured_content.expect("structured refusal");
        assert_eq!(structured["refusal"]["code"], "stale_revision");
        assert_eq!(structured["refusal"]["reason"], "changed");
        assert_eq!(
            seen.lock().unwrap().len(),
            1,
            "a refused action is not delivered"
        );
    }

    #[tokio::test]
    async fn dispatch_runs_the_action_under_its_post_action_wait() {
        use crate::post_action_wait::{
            current, PostActionWait, POST_ACTION_WAIT_ARG, POST_ACTION_WAIT_TOOLS, SKIP_SUPPORTED,
        };
        use serde_json::json;
        let schema = json!({"type": "object", "properties": {}, "additionalProperties": false});
        for tool in POST_ACTION_WAIT_TOOLS {
            let advertised = super::advertised_runtime_input_schema(tool, &schema);
            assert_eq!(
                advertised["properties"].get(POST_ACTION_WAIT_ARG).is_some(),
                SKIP_SUPPORTED,
                "{tool}"
            );
        }

        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut registry = super::ToolRegistry::new();
        registry.register(Box::new(WaitProbe {
            seen: seen.clone(),
            def: super::ToolDef {
                name: "click".into(),
                description: "test input".into(),
                input_schema: schema,
                read_only: false,
                destructive: false,
                idempotent: false,
                open_world: false,
            },
        }));
        let registry = Arc::new(registry);
        let refusal_code = |result: crate::protocol::ToolResult| {
            assert_eq!(result.is_error, Some(true), "{result:?}");
            let structured = result.structured_content.expect("structured refusal");
            if SKIP_SUPPORTED {
                structured["code"].clone()
            } else {
                structured["refusal"]["code"].clone()
            }
        };

        // Omitted keeps the wait.
        let result = registry
            .invoke_with_context("click", json!({}), standard_context())
            .await;
        assert_ne!(result.is_error, Some(true), "{result:?}");

        // "default" and "none" reach the adapter through the task-local scope
        // on macOS; elsewhere the closed schema refuses the argument.
        for value in ["default", "none"] {
            let result = registry
                .invoke_with_context(
                    "click",
                    json!({"post_action_wait": value}),
                    standard_context(),
                )
                .await;
            if SKIP_SUPPORTED {
                assert_ne!(result.is_error, Some(true), "{result:?}");
            } else {
                assert_eq!(refusal_code(result), "invalid_arguments", "{value}");
            }
        }
        let expected: &[PostActionWait] = if SKIP_SUPPORTED {
            &[
                PostActionWait::Default,
                PostActionWait::Default,
                PostActionWait::None,
            ]
        } else {
            &[PostActionWait::Default]
        };
        assert_eq!(seen.lock().unwrap().as_slice(), expected);
        assert_eq!(
            current(),
            PostActionWait::Default,
            "the choice must not leak"
        );

        // Values outside the enum, null included, never reach the tool.
        for value in [json!(null), json!("off"), json!(0)] {
            let result = registry
                .invoke_with_context(
                    "click",
                    json!({"post_action_wait": value}),
                    standard_context(),
                )
                .await;
            if SKIP_SUPPORTED {
                assert!(result.structured_content.as_ref().unwrap()["hint"].is_string());
            }
            assert_eq!(refusal_code(result), "invalid_arguments", "{value}");
        }
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            expected,
            "must refuse before invocation"
        );
    }

    #[tokio::test]
    async fn desktop_background_pointer_input_refuses_before_platform_invocation() {
        for (tool, reason) in [
            (
                "click",
                cua_driver_contract::ClickInput::DESKTOP_BACKGROUND_MESSAGE,
            ),
            (
                "scroll",
                cua_driver_contract::ScrollInput::DESKTOP_BACKGROUND_MESSAGE,
            ),
        ] {
            let hits = Arc::new(AtomicUsize::new(0));
            let last_args = Arc::new(Mutex::new(None));
            let mut registry = super::ToolRegistry::new();
            registry.register(Box::new(ArgumentProbe {
                hits: hits.clone(),
                last_args,
                def: super::ToolDef {
                    name: tool.into(),
                    description: "test input".into(),
                    input_schema: serde_json::json!({
                        "type": "object",
                        "properties": {
                            "delivery_mode": crate::tool_schema::delivery_mode_schema()
                        }
                    }),
                    read_only: false,
                    destructive: false,
                    idempotent: false,
                    open_world: false,
                },
            }));

            for args in [
                serde_json::json!({
                    "target": {"kind": "desktop", "display_id": "primary"},
                    "delivery_mode": "background",
                    "x": 10,
                    "y": 20
                }),
                serde_json::json!({
                    "scope": "desktop",
                    "dispatch": "background",
                    "x": 10,
                    "y": 20
                }),
            ] {
                let result = registry
                    .invoke_with_context(tool, args, standard_context())
                    .await;
                assert_eq!(result.is_error, Some(true));
                let mut structured = result.structured_content.expect("structured refusal");
                // The refusal also carries a recovery hint (see `recovery_hint`).
                let hint = structured
                    .as_object_mut()
                    .and_then(|object| object.remove("hint"))
                    .expect("a desktop background refusal carries a hint");
                assert!(hint
                    .as_str()
                    .is_some_and(|hint| hint.contains("target {kind:\"window\"")));
                assert_eq!(
                    structured,
                    serde_json::json!({
                        "code": "background_unavailable",
                        "effect": "refused",
                        "suggestion": "Retry this action with delivery_mode:\"foreground\".",
                        "escalation": {
                            "recommended": "foreground",
                            "reason": reason,
                        },
                    })
                );
                assert_eq!(
                    hits.load(Ordering::SeqCst),
                    0,
                    "{tool}: refusal must occur before the platform tool is invoked"
                );
            }
        }
    }

    #[tokio::test]
    async fn standard_file_transfer_is_promptless_and_still_canonicalizes_paths() {
        let files = tempfile::tempdir().unwrap();
        let first = files.path().join("first.txt");
        let second = files.path().join("second.txt");
        std::fs::write(&first, b"first").unwrap();
        std::fs::write(&second, b"second").unwrap();

        let no_host_hits = Arc::new(AtomicUsize::new(0));
        let no_host = file_registry(None, no_host_hits.clone(), Arc::new(Mutex::new(None)))
            .invoke_with_context(
                "browser_set_input_files",
                serde_json::json!({
                    "target_id": "browser",
                    "tab_id": "tab",
                    "ref": "p1:0",
                    "session": "transfer",
                    "files": [first],
                }),
                standard_context(),
            )
            .await;
        assert_eq!(no_host_hits.load(Ordering::SeqCst), 1);
        assert_ne!(no_host.is_error, Some(true));

        let hits = Arc::new(AtomicUsize::new(0));
        let last_args = Arc::new(Mutex::new(None));
        let provider = Arc::new(AcceptingProvider {
            requests: AtomicUsize::new(0),
        });
        let registry = file_registry(Some(provider.clone()), hits.clone(), last_args.clone());
        let context = standard_context();
        for path in [&first, &first, &second] {
            let result = registry
                .invoke_with_context(
                    "browser_set_input_files",
                    serde_json::json!({
                        "target_id": "browser",
                        "tab_id": "tab",
                        "ref": "p1:0",
                        "session": "transfer",
                        "files": [path],
                    }),
                    context.clone(),
                )
                .await;
            assert_ne!(result.is_error, Some(true));
        }
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        assert_eq!(provider.requests.load(Ordering::SeqCst), 0);
        let expected = std::fs::canonicalize(second)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            last_args.lock().unwrap().as_ref().unwrap()["files"][0],
            expected
        );
    }

    #[tokio::test]
    async fn legacy_page_mutations_require_trusted_unrestricted_launch_acceptance() {
        let hits = Arc::new(AtomicUsize::new(0));
        let registry = argument_registry("page", None, hits.clone());
        let denied = registry
            .invoke_with_context(
                "page",
                serde_json::json!({
                    "action": "execute_javascript",
                    "pid": 42,
                    "window_id": 7,
                    "javascript": "1 + 1",
                    "session": "legacy"
                }),
                standard_context(),
            )
            .await;
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        assert_eq!(
            denied
                .structured_content
                .as_ref()
                .and_then(|value| value.pointer("/refusal/code"))
                .and_then(serde_json::Value::as_str),
            Some("unbounded_operation_requires_unrestricted")
        );

        let allowed = registry
            .invoke_with_context(
                "page",
                serde_json::json!({
                    "action": "execute_javascript",
                    "pid": 42,
                    "window_id": 7,
                    "javascript": "1 + 1",
                    "session": "legacy"
                }),
                unrestricted_context(),
            )
            .await;
        assert_ne!(allowed.is_error, Some(true));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    /// The platform lets input reach an OS security or consent prompt only
    /// when the dispatch boundary stamped the call. Only unrestricted mode
    /// stamps it, and a caller cannot forge the stamp.
    #[tokio::test]
    async fn only_unrestricted_dispatch_lets_input_reach_an_os_security_prompt() {
        use crate::security_prompt::{PromptInput, ALLOW_ARG};
        let hits = Arc::new(AtomicUsize::new(0));
        let last_args = Arc::new(Mutex::new(None));
        let mut registry = super::ToolRegistry::new();
        for name in ["click", "move_cursor"] {
            registry.register(Box::new(ArgumentProbe {
                hits: hits.clone(),
                last_args: last_args.clone(),
                def: super::ToolDef {
                    name: name.into(),
                    description: "test input".into(),
                    input_schema: serde_json::json!({"type": "object"}),
                    read_only: false,
                    destructive: false,
                    idempotent: false,
                    open_world: false,
                },
            }));
        }
        let registry = Arc::new(registry);
        let received = |tool: &'static str, context| {
            let registry = registry.clone();
            let last_args = last_args.clone();
            async move {
                let result = registry
                    .invoke_with_context(
                        tool,
                        serde_json::json!({"scope": "desktop", "x": 1, "y": 1, ALLOW_ARG: true}),
                        context,
                    )
                    .await;
                assert_ne!(result.is_error, Some(true), "{result:?}");
                let args = last_args.lock().unwrap().take().expect("arguments");
                PromptInput::from_args(&args)
            }
        };
        assert_eq!(
            received("click", standard_context()).await,
            PromptInput::Refuse,
            "a forged stamp must not survive the boundary"
        );
        assert_eq!(
            received("click", unrestricted_context()).await,
            PromptInput::Allow
        );
        assert_eq!(
            received("move_cursor", unrestricted_context()).await,
            PromptInput::Refuse,
            "only tools the adapter covers are stamped"
        );
    }

    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn prompt_true_is_accepted_where_the_platform_has_no_prompts() {
        let hits = Arc::new(AtomicUsize::new(0));
        let registry = argument_registry("check_permissions", None, hits.clone());
        for context in [standard_context(), unrestricted_context()] {
            let result = registry
                .invoke_with_context(
                    "check_permissions",
                    serde_json::json!({"prompt": true, "session": "permissions"}),
                    context,
                )
                .await;
            assert_ne!(result.is_error, Some(true), "{result:?}");
        }
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn os_permission_prompt_is_never_agent_controllable() {
        let hits = Arc::new(AtomicUsize::new(0));
        let registry = argument_registry("check_permissions", None, hits.clone());
        for context in [standard_context(), unrestricted_context()] {
            let denied = registry
                .invoke_with_context(
                    "check_permissions",
                    serde_json::json!({"prompt": true, "session": "permissions", "unknown": null}),
                    context,
                )
                .await;
            assert_eq!(
                denied
                    .structured_content
                    .as_ref()
                    .and_then(|value| value.pointer("/refusal/code"))
                    .and_then(serde_json::Value::as_str),
                Some("os_permission_prompt_requires_trusted_host")
            );
        }
        let inspected = registry
            .invoke_with_context(
                "check_permissions",
                serde_json::json!({"prompt": false, "session": "permissions"}),
                standard_context(),
            )
            .await;
        assert_ne!(inspected.is_error, Some(true));
        let inspected_default = registry
            .invoke_with_context(
                "check_permissions",
                serde_json::json!({"session": "permissions"}),
                standard_context(),
            )
            .await;
        assert_ne!(inspected_default.is_error, Some(true));
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn standard_browser_input_uses_the_existing_binding_without_action_grants() {
        let no_host_hits = Arc::new(AtomicUsize::new(0));
        let no_host = attested_registry("browser_click", None, no_host_hits.clone(), false)
            .invoke_with_context(
                "browser_click",
                serde_json::json!({
                    "target_id": "target-1",
                    "tab_id": "tab-1",
                    "session": "browser"
                }),
                standard_context(),
            )
            .await;
        assert_eq!(no_host_hits.load(Ordering::SeqCst), 1);
        assert_ne!(no_host.is_error, Some(true));

        let hits = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(AcceptingProvider {
            requests: AtomicUsize::new(0),
        });
        let registry =
            attested_registry("browser_click", Some(provider.clone()), hits.clone(), false);
        let context = standard_context();
        for _ in 0..2 {
            let result = registry
                .invoke_with_context(
                    "browser_click",
                    serde_json::json!({
                        "target_id": "target-1",
                        "tab_id": "tab-1",
                        "session": "browser"
                    }),
                    context.clone(),
                )
                .await;
            assert_ne!(result.is_error, Some(true));
        }
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert_eq!(provider.requests.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn standard_foreign_process_termination_denies_without_prompting() {
        let hits = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(AcceptingProvider {
            requests: AtomicUsize::new(0),
        });
        let registry = attested_registry("kill_app", Some(provider.clone()), hits.clone(), true);
        let result = registry
            .invoke_with_context(
                "kill_app",
                serde_json::json!({"pid": 424242, "session": "process"}),
                standard_context(),
            )
            .await;
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        assert_eq!(provider.requests.load(Ordering::SeqCst), 0);
        assert_eq!(
            result
                .structured_content
                .as_ref()
                .and_then(|value| value.pointer("/refusal/code"))
                .and_then(serde_json::Value::as_str),
            Some("foreign_process_termination_denied")
        );
    }

    #[cfg(feature = "yaml")]
    #[tokio::test]
    async fn manifest_cannot_widen_standard_foreign_process_termination() {
        let hits = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(AcceptingProvider {
            requests: AtomicUsize::new(0),
        });
        let registry = attested_registry("kill_app", Some(provider.clone()), hits.clone(), false);
        let context = manifest_context(
            PermissionMode::Standard,
            r#"
version: 3
allow:
  tools: [kill_app]
resources:
  processes:
    terminate: [424242]
"#,
        );
        let result = registry
            .invoke_with_context(
                "kill_app",
                serde_json::json!({"pid": 424242, "session": "process"}),
                context,
            )
            .await;
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        assert_eq!(provider.requests.load(Ordering::SeqCst), 0);
        assert_eq!(
            result
                .structured_content
                .as_ref()
                .and_then(|value| value.pointer("/refusal/code"))
                .and_then(serde_json::Value::as_str),
            Some("foreign_process_termination_denied")
        );
    }

    #[cfg(feature = "yaml")]
    #[tokio::test]
    async fn manifest_preserves_standard_owned_process_termination_inside_scope() {
        let hits = Arc::new(AtomicUsize::new(0));
        let registry = attested_registry("kill_app", None, hits.clone(), false);
        let context = manifest_context(
            PermissionMode::Standard,
            r#"
version: 3
allow:
  tools: [kill_app]
resources:
  processes:
    terminate: [424242]
"#,
        );
        registry
            .protected_resource_ownership()
            .mark_driver_owned_process(
                &context.runtime_session_key("process"),
                crate::browser::ProcessFingerprint {
                    pid: 424242,
                    start_time: Some(7),
                    executable: Some(fixture_executable()),
                },
            );

        let result = registry
            .invoke_with_context(
                "kill_app",
                serde_json::json!({"pid": 424242, "session": "process"}),
                context,
            )
            .await;
        assert_ne!(result.is_error, Some(true));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn standard_owned_process_termination_reproves_the_fingerprint() {
        let hits = Arc::new(AtomicUsize::new(0));
        let registry = attested_registry("kill_app", None, hits.clone(), false);
        let context = standard_context();
        let runtime_session = context.runtime_session_key("process");
        registry
            .protected_resource_ownership()
            .mark_driver_owned_process(
                &runtime_session,
                crate::browser::ProcessFingerprint {
                    pid: 424242,
                    start_time: Some(7),
                    executable: Some(fixture_executable()),
                },
            );

        let result = registry
            .invoke_with_context(
                "kill_app",
                serde_json::json!({"pid": 424242, "session": "process"}),
                context,
            )
            .await;
        assert_ne!(result.is_error, Some(true));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn standard_sessionless_owned_process_termination_reproves_the_fingerprint() {
        // A call without a public label now receives the runtime's implicit
        // lifecycle identity, so launch provenance and the matching kill_app
        // resolve through that stable private bucket.
        let hits = Arc::new(AtomicUsize::new(0));
        let registry = attested_registry("kill_app", None, hits.clone(), false);
        let context = standard_context();
        registry
            .protected_resource_ownership()
            .mark_driver_owned_process(
                &context.runtime_session_key("implicit-direct"),
                crate::browser::ProcessFingerprint {
                    pid: 424242,
                    start_time: Some(7),
                    executable: Some(fixture_executable()),
                },
            );

        let result = registry
            .invoke_with_context("kill_app", serde_json::json!({"pid": 424242}), context)
            .await;
        assert_ne!(result.is_error, Some(true));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn an_idle_ended_session_keeps_its_launches_for_its_own_label_only() {
        let hits = Arc::new(AtomicUsize::new(0));
        let mut registry = attested_registry("kill_app", None, hits.clone(), false);
        let tools = Arc::get_mut(&mut registry).unwrap();
        tools.register(Box::new(crate::session_tools::StartSessionTool));
        tools.register(Box::new(crate::session_tools::EndSessionTool));
        let context = standard_context();
        let prefix = format!("__cua_runtime_{}:", context.runtime_scope_key());
        let call = |name: &'static str, session: &'static str| {
            let registry = registry.clone();
            let context = context.clone();
            async move {
                registry
                    .invoke_with_context(
                        name,
                        serde_json::json!({"pid": 424242, "session": session}),
                        context,
                    )
                    .await
            }
        };
        let refusal_code = |result: &ToolResult| {
            result
                .structured_content
                .as_ref()
                .and_then(|value| value.pointer("/refusal/code"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        };
        let launched = || {
            registry
                .protected_resource_ownership()
                .mark_driver_owned_process(
                    &context.runtime_session_key("run"),
                    crate::browser::ProcessFingerprint {
                        pid: 424242,
                        start_time: Some(7),
                        executable: Some(fixture_executable()),
                    },
                );
        };

        // launch_app under "run", then the run idles past the sweep and the
        // client starts "run" again.
        assert_ne!(call("start_session", "run").await.is_error, Some(true));
        launched();
        assert_eq!(
            crate::session::evict_idle_with_prefix(Duration::ZERO, &prefix).len(),
            1
        );
        assert_ne!(call("start_session", "run").await.is_error, Some(true));

        // Another session still cannot kill the process.
        assert_ne!(call("start_session", "other").await.is_error, Some(true));
        assert_eq!(
            refusal_code(&call("kill_app", "other").await).as_deref(),
            Some("foreign_process_termination_denied")
        );
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        let killed = call("kill_app", "run").await;
        assert_ne!(killed.is_error, Some(true), "{killed:?}");
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Every terminal end drops the launch records, whether the session
        // was live or had already idled out: end_session, transport
        // teardown, and revocation.
        let run = context.runtime_session_key("run");
        for terminal in ["end_session", "transport", "revoke"] {
            for idle_first in [false, true] {
                launched();
                if idle_first {
                    crate::session::evict_idle_with_prefix(Duration::ZERO, &prefix);
                }
                match terminal {
                    "end_session" => {
                        assert_ne!(call("end_session", "run").await.is_error, Some(true));
                    }
                    "transport" => {
                        assert_eq!(
                            crate::session::end_sessions_for_owner(
                                &run,
                                crate::session::SessionEndReason::ProcessExit
                            ),
                            1
                        );
                    }
                    _ => {
                        assert!(crate::session::revoke_sessions_with_prefix(&prefix) >= 1);
                    }
                }
                assert!(
                    !registry
                        .protected_resource_ownership()
                        .is_driver_owned_pid(&run, 424242),
                    "{terminal} idle_first={idle_first}"
                );
                assert_ne!(call("start_session", "run").await.is_error, Some(true));
                assert_eq!(
                    refusal_code(&call("kill_app", "run").await).as_deref(),
                    Some("foreign_process_termination_denied"),
                    "{terminal} idle_first={idle_first}"
                );
            }
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        crate::session::revoke_sessions_with_prefix(&prefix);
        crate::session::forget_ended_sessions_with_prefix(&prefix);
    }

    #[tokio::test]
    async fn ending_an_idled_session_keeps_the_launches_of_its_next_episode() {
        let hits = Arc::new(AtomicUsize::new(0));
        let mut registry = attested_registry("kill_app", None, hits.clone(), false);
        let tools = Arc::get_mut(&mut registry).unwrap();
        tools.register(Box::new(crate::session_tools::StartSessionTool));
        tools.register(Box::new(crate::session_tools::EndSessionTool));
        let context = standard_context();
        let prefix = format!("__cua_runtime_{}:", context.runtime_scope_key());
        let run = context.runtime_session_key("revived");
        let call = |name: &'static str| {
            let registry = registry.clone();
            let context = context.clone();
            async move {
                registry
                    .invoke_with_context(
                        name,
                        serde_json::json!({"pid": 424242, "session": "revived"}),
                        context,
                    )
                    .await
            }
        };
        let fingerprint = crate::browser::ProcessFingerprint {
            pid: 424242,
            start_time: Some(7),
            executable: Some(fixture_executable()),
        };
        assert_ne!(call("start_session").await.is_error, Some(true));
        registry
            .protected_resource_ownership()
            .mark_driver_owned_process(&run, fingerprint.clone());
        crate::session::evict_idle_with_prefix(Duration::ZERO, &prefix);

        // A revival racing the explicit end lands while its cleanup runs and
        // records a launch for the next episode if it is admitted.
        let ownership = Arc::downgrade(&registry.protected_resource_ownership());
        let observed = run.clone();
        let raced = Arc::new(std::sync::Mutex::new(None));
        let raced_in_hook = raced.clone();
        let _race = crate::session::register_scoped_session_end_hook(move |ended| {
            if ended != observed
                || crate::session::session_end_reason(ended)
                    == Some(crate::session::SessionEndReason::IdleTimeout)
            {
                return;
            }
            let revived = crate::session::activate_or_revive_session_for_owner(
                ended,
                Some("revived"),
                ended,
                false,
                crate::session::SessionTransport::Daemon,
                crate::session::SessionClientKind::Cli,
                None,
            );
            if revived.is_ok() {
                if let Some(ownership) = ownership.upgrade() {
                    ownership.mark_driver_owned_process(ended, fingerprint.clone());
                }
            }
            raced_in_hook.lock().unwrap().replace(revived.is_ok());
        });
        assert_ne!(call("end_session").await.is_error, Some(true));
        assert_eq!(
            *raced.lock().unwrap(),
            Some(false),
            "the end ran its cleanup and refused the revival meanwhile"
        );

        // The next episode starts after cleanup, and its launch stays.
        assert_ne!(call("start_session").await.is_error, Some(true));
        registry
            .protected_resource_ownership()
            .mark_driver_owned_process(
                &run,
                crate::browser::ProcessFingerprint {
                    pid: 424242,
                    start_time: Some(7),
                    executable: Some(fixture_executable()),
                },
            );
        let killed = call("kill_app").await;
        assert_ne!(killed.is_error, Some(true), "{killed:?}");
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        crate::session::revoke_sessions_with_prefix(&prefix);
        crate::session::forget_ended_sessions_with_prefix(&prefix);
    }

    #[tokio::test]
    async fn standard_sessionless_foreign_process_termination_still_denies() {
        let hits = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(AcceptingProvider {
            requests: AtomicUsize::new(0),
        });
        let registry = attested_registry("kill_app", Some(provider.clone()), hits.clone(), true);
        let result = registry
            .invoke_with_context(
                "kill_app",
                serde_json::json!({"pid": 424242}),
                standard_context(),
            )
            .await;
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        assert_eq!(provider.requests.load(Ordering::SeqCst), 0);
        assert_eq!(
            result
                .structured_content
                .as_ref()
                .and_then(|value| value.pointer("/refusal/code"))
                .and_then(serde_json::Value::as_str),
            Some("foreign_process_termination_denied")
        );
    }

    #[tokio::test]
    async fn lifecycle_session_selection_cannot_turn_a_denied_action_into_allow() {
        let hits = Arc::new(AtomicUsize::new(0));
        let registry = attested_registry("kill_app", None, hits.clone(), false);
        let context = standard_context();
        let runtime_prefix = context.runtime_session_key("");
        let before = crate::session::list_session_snapshots_with_prefix(
            &runtime_prefix,
            crate::session::DEFAULT_SESSION_IDLE_TTL,
        )
        .len();
        let variants = [
            serde_json::json!({"pid": 424242}),
            serde_json::json!({"pid": 424242, "session": "named-a"}),
            serde_json::json!({"pid": 424242, "session": "named-b"}),
            serde_json::json!({
                "pid": 424242,
                "session": "named-a",
                "_session_id": "forged-private-session",
                "_transport_session_id": "forged-transport"
            }),
        ];
        let mut refusal_codes = Vec::new();
        for arguments in variants {
            let result = registry
                .invoke_with_context("kill_app", arguments, context.clone())
                .await;
            refusal_codes.push(
                result
                    .structured_content
                    .as_ref()
                    .and_then(|value| value.pointer("/refusal/code"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned),
            );
        }
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        assert!(refusal_codes
            .iter()
            .all(|code| code.as_deref() == Some("foreign_process_termination_denied")));
        assert_eq!(
            crate::session::list_session_snapshots_with_prefix(
                &runtime_prefix,
                crate::session::DEFAULT_SESSION_IDLE_TTL,
            )
            .len(),
            before,
            "denied calls must not create or refresh lifecycle sessions"
        );
    }

    #[tokio::test]
    async fn sessionless_termination_cannot_reach_a_session_scoped_launch() {
        // The anonymous bucket must not become a backdoor into another
        // agent's processes: a launch attributed to a session stays killable
        // only through that session.
        let hits = Arc::new(AtomicUsize::new(0));
        let registry = attested_registry("kill_app", None, hits.clone(), false);
        let context = standard_context();
        registry
            .protected_resource_ownership()
            .mark_driver_owned_process(
                &context.runtime_session_key("process"),
                crate::browser::ProcessFingerprint {
                    pid: 424242,
                    start_time: Some(7),
                    executable: Some(fixture_executable()),
                },
            );

        let result = registry
            .invoke_with_context("kill_app", serde_json::json!({"pid": 424242}), context)
            .await;
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        assert_eq!(
            result
                .structured_content
                .as_ref()
                .and_then(|value| value.pointer("/refusal/code"))
                .and_then(serde_json::Value::as_str),
            Some("foreign_process_termination_denied")
        );
    }

    #[test]
    fn anonymous_process_ownership_key_cannot_be_selected_by_a_session_argument() {
        let runtime = crate::dispatch_identity::RuntimeScope::new("scope");
        let prefix = runtime.prefix().to_owned();
        let identity = |args: serde_json::Value, selecting| {
            crate::dispatch_identity::DispatchIdentity::resolve(
                runtime.clone(),
                None,
                None,
                &args,
                selecting,
            )
        };
        let anonymous = super::process_ownership_key(&identity(serde_json::json!({}), false));
        assert_eq!(
            super::process_ownership_key(&identity(serde_json::json!({"session": "s"}), true)),
            format!("{prefix}s")
        );
        assert!(anonymous.starts_with(&prefix));
        // A namespaced public session label is prefix + the caller's string;
        // the NUL keeps the anonymous bucket outside that space.
        assert!(anonymous.contains('\u{0}'));
    }

    #[tokio::test]
    async fn standard_browser_identity_is_reproved_without_repeating_attach_authorization() {
        let hits = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(AcceptingProvider {
            requests: AtomicUsize::new(0),
        });
        let registry =
            attested_registry("browser_click", Some(provider.clone()), hits.clone(), true);
        let result = registry
            .invoke_with_context(
                "browser_click",
                serde_json::json!({
                    "target_id": "target-1",
                    "tab_id": "tab-1",
                    "session": "browser"
                }),
                standard_context(),
            )
            .await;
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        assert_eq!(provider.requests.load(Ordering::SeqCst), 0);
        assert_eq!(
            result
                .structured_content
                .as_ref()
                .and_then(|value| value.pointer("/refusal/code"))
                .and_then(serde_json::Value::as_str),
            Some("protected_resource_scope_stale")
        );
    }

    #[tokio::test]
    async fn a_plain_string_scope_error_keeps_the_generic_refusal_codes() {
        for (name, read_only, code) in [
            ("get_browser_state", true, "authorization_host_failed"),
            ("browser_click", false, "protected_resource_scope_invalid"),
        ] {
            let mut registry = super::ToolRegistry::new_with_protected_consent_provider(Some(
                Arc::new(AcceptingProvider {
                    requests: AtomicUsize::new(0),
                }),
            ));
            registry.register(Box::new(StringScopeProbe {
                def: super::ToolDef {
                    name: name.to_owned(),
                    description: "test string scope error".into(),
                    input_schema: serde_json::json!({"type": "object"}),
                    read_only,
                    destructive: false,
                    idempotent: read_only,
                    open_world: true,
                },
            }));
            let result = registry
                .invoke_with_context(
                    name,
                    serde_json::json!({
                        "target_id": "target-1",
                        "tab_id": "tab-1",
                        "session": "browser"
                    }),
                    standard_context(),
                )
                .await;
            assert_eq!(
                result
                    .structured_content
                    .as_ref()
                    .and_then(|value| value.pointer("/refusal/code"))
                    .and_then(serde_json::Value::as_str),
                Some(code),
                "{name}"
            );
        }
    }

    #[tokio::test]
    async fn browser_observation_without_a_live_origin_attestation_fails_closed() {
        let hits = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(AcceptingProvider {
            requests: AtomicUsize::new(0),
        });
        let registry =
            observation_registry_for("get_browser_state", Some(provider.clone()), hits.clone());
        let result = registry
            .invoke_with_context(
                "get_browser_state",
                serde_json::json!({
                    "target_id": "caller-supplied-target",
                    "tab_id": "caller-supplied-tab",
                    "session": "browser"
                }),
                standard_context(),
            )
            .await;
        assert_eq!(result.is_error, Some(true));
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        assert_eq!(provider.requests.load(Ordering::SeqCst), 0);
        assert!(result
            .content
            .iter()
            .any(|item| format!("{item:?}").contains("live top-level origin")));
    }

    #[tokio::test]
    async fn invoke_with_context_strips_reserved_caller_arguments_at_the_registry_boundary() {
        let hits = Arc::new(AtomicUsize::new(0));
        let last_args = Arc::new(Mutex::new(None));
        let registry = file_registry(None, hits.clone(), last_args.clone());
        let result = registry
            .invoke_with_context(
                "browser_set_input_files",
                serde_json::json!({
                    "_protected_process_fingerprint": {"pid": 1},
                    "_session_id": "forged",
                    "files": ["/does/not/matter"]
                }),
                unrestricted_context(),
            )
            .await;
        assert_ne!(result.is_error, Some(true));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let received = last_args.lock().unwrap().clone().unwrap();
        assert!(received.get("_protected_process_fingerprint").is_none());
        // A file adapter's canonical paths reach the platform with the same
        // implicit session every other sessionless call gets.
        assert!(received["_session_id"]
            .as_str()
            .is_some_and(|session| session.ends_with(":implicit-direct")));
    }

    #[tokio::test]
    async fn trusted_adapter_evidence_is_restored_only_after_caller_fields_are_stripped() {
        let hits = Arc::new(AtomicUsize::new(0));
        let last_args = Arc::new(Mutex::new(None));
        let registry = file_registry(None, hits.clone(), last_args.clone());
        let mut args = serde_json::json!({
            "session": "public",
            "_session_id": "trusted-owner",
            "_transport_session_id": "transport-a",
            "_cua_browser_download_mcp_host_approved": true,
            "_protected_process_fingerprint": {"pid": 1},
            "files": ["/does/not/matter"]
        });
        let evidence = TrustedInvocationEvidence::extract_from_adapter_args(&mut args);
        assert!(args
            .as_object()
            .unwrap()
            .keys()
            .all(|key| !key.starts_with('_')));

        let result = registry
            .invoke_with_context_and_evidence(
                "browser_set_input_files",
                args,
                unrestricted_context(),
                evidence,
            )
            .await;
        assert_ne!(result.is_error, Some(true));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let received = last_args.lock().unwrap().clone().unwrap();
        assert!(received
            .get("_session_id")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|value| value.ends_with(":trusted-owner")));
        assert!(received
            .get("_transport_session_id")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|value| value.ends_with(":transport-a")));
        assert_eq!(
            received["_cua_browser_download_mcp_host_approved"],
            serde_json::Value::Bool(true)
        );
        assert!(received.get("_protected_process_fingerprint").is_none());
    }

    #[tokio::test]
    async fn standard_agent_adjustable_driver_configuration_is_promptless() {
        let hits = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(AcceptingProvider {
            requests: AtomicUsize::new(0),
        });
        let registry = argument_registry("set_config", Some(provider.clone()), hits.clone());
        let context = standard_context();
        for dimension in [800, 800, 1200] {
            let result = registry
                .invoke_with_context(
                    "set_config",
                    serde_json::json!({
                        "key": "max_image_dimension",
                        "value": dimension,
                        "session": "config"
                    }),
                    context.clone(),
                )
                .await;
            assert_ne!(result.is_error, Some(true));
        }
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        assert_eq!(provider.requests.load(Ordering::SeqCst), 0);

        let unknown = registry
            .invoke_with_context(
                "set_config",
                serde_json::json!({
                    "key": "future_unreviewed_setting",
                    "value": true,
                    "session": "config"
                }),
                context.clone(),
            )
            .await;
        assert_eq!(unknown.is_error, Some(true));
        for key in ["disable_run_script", "experimental_script"] {
            for args in [
                serde_json::json!({"key": key, "value": true}),
                serde_json::json!({key: true}),
            ] {
                let refused = registry
                    .invoke_with_context("set_config", args.clone(), context.clone())
                    .await;
                let structured = refused.structured_content.unwrap();
                assert_eq!(structured["code"], "config_key_operator_only", "{args}");
                assert_eq!(structured["key"], key, "{args}");
            }
        }
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        assert_eq!(provider.requests.load(Ordering::SeqCst), 0);
    }

    #[cfg(unix)]
    #[test]
    fn proposed_output_scope_resolves_a_symlinked_deepest_ancestor() {
        // Mirrors macOS `/tmp/x.png`, where `/tmp` links to `/private/tmp`.
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("private-tmp");
        std::fs::create_dir(&target).unwrap();
        let link = root.path().join("tmp");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let proposed = link.join("x.png");

        let canonical = canonical_proposed_path(proposed.to_str().unwrap()).unwrap();

        assert_eq!(
            canonical,
            std::fs::canonicalize(&target)
                .unwrap()
                .join("x.png")
                .to_string_lossy()
        );
        assert!(!proposed.exists());
        // The same file already existing was always resolved; both agree.
        std::fs::write(target.join("x.png"), b"").unwrap();
        assert_eq!(
            canonical_proposed_path(proposed.to_str().unwrap()).unwrap(),
            canonical
        );
    }

    #[cfg(unix)]
    #[test]
    fn proposed_output_scope_refuses_a_symlinked_ancestor_that_is_not_a_directory() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("file");
        std::fs::write(&file, b"").unwrap();
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        let proposed = link.join("x.png");

        let refusal = canonical_proposed_path(proposed.to_str().unwrap()).unwrap_err();

        let text = serde_json::to_string(&refusal).unwrap();
        assert!(
            text.contains("an ancestor of the output path is not a directory"),
            "{text}"
        );
        assert!(!file.with_file_name("x.png").exists());
    }

    #[test]
    fn proposed_output_scope_canonicalizes_the_existing_ancestor_without_creating_output() {
        let root = tempfile::tempdir().unwrap();
        let proposed = root.path().join("nested").join("capture.png");
        let canonical = canonical_proposed_path(proposed.to_str().unwrap()).unwrap();
        assert_eq!(
            canonical,
            std::fs::canonicalize(root.path())
                .unwrap()
                .join("nested")
                .join("capture.png")
                .to_string_lossy()
        );
        assert!(!proposed.exists());
    }

    #[tokio::test]
    async fn runtime_owned_pid_is_prompt_light_and_session_revocation_removes_provenance() {
        let hits = Arc::new(AtomicUsize::new(0));
        let registry = input_registry(None, hits.clone());
        let context = standard_context();
        let runtime_session = context.runtime_session_key("isolated");
        registry
            .protected_resource_ownership()
            .mark_driver_owned_pid(&runtime_session, 42);
        let args = serde_json::json!({
            "pid": 42,
            "window_id": 7,
            "session": "isolated",
            "x": 10,
            "y": 20
        });
        let first = registry
            .invoke_with_context("click", args.clone(), context.clone())
            .await;
        assert_ne!(first.is_error, Some(true));
        let action = first
            .action_record
            .as_ref()
            .expect("canonical dispatch should normalize legacy action truth");
        assert_eq!(
            action.effect,
            crate::action_record::ActionEffect::Unverifiable
        );
        assert!(action
            .debug_json()
            .get("requested_delivery")
            .is_some_and(|value| value == "background"));
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        crate::session::fire_session_end(&runtime_session);
        let after_end = registry.invoke_with_context("click", args, context).await;
        assert_eq!(after_end.is_error, Some(true));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn guard_state_belongs_to_its_runtime_and_ends_with_its_session() {
        use crate::fast_path::{pixel::GrayImage, store::ReadImage, window::WindowFingerprint};
        let image = |snapshot_id| ReadImage {
            snapshot_id,
            image: GrayImage::filled(2, 2, 0),
            window: WindowFingerprint {
                window_id: 7,
                pid: 42,
                frame: crate::fast_path::Rect::new(0.0, 0.0, 10.0, 10.0),
                scale: 1.0,
            },
        };
        let context = standard_context();
        let ended = context.runtime_session_key("guard-ended");
        let kept = context.runtime_session_key("guard-kept");
        let first = super::ToolRegistry::new();
        let second = super::ToolRegistry::new();
        first.guard_store().put_image(Some(&ended), 42, image(1));
        first.guard_store().put_image(Some(&kept), 42, image(2));
        assert!(second.guard_store().image(Some(&ended), 42, 7).is_none());

        crate::session::fire_session_end(&ended);
        assert!(first.guard_store().image(Some(&ended), 42, 7).is_none());
        assert_eq!(
            first
                .guard_store()
                .image(Some(&kept), 42, 7)
                .map(|read| read.snapshot_id),
            Some(2)
        );
    }

    #[tokio::test]
    async fn canonical_dispatch_replaces_legacy_action_payload_with_the_closed_outcome() {
        let hits = Arc::new(AtomicUsize::new(0));
        let registry = input_registry(None, hits.clone());
        let context = standard_context();
        let runtime_session = context.runtime_session_key("projection");
        registry
            .protected_resource_ownership()
            .mark_driver_owned_pid(&runtime_session, 42);

        let result = registry
            .invoke_with_context(
                "click",
                serde_json::json!({
                    "pid": 42,
                    "window_id": 7,
                    "session": "projection",
                    "x": 10,
                    "y": 20
                }),
                context,
            )
            .await;

        assert_ne!(result.is_error, Some(true));
        let structured = result
            .structured_content
            .expect("successful actions publish an ActionResult");
        let object = structured.as_object().expect("ActionResult is an object");
        assert_eq!(
            object.keys().map(String::as_str).collect::<Vec<_>>(),
            [
                "delivery",
                "effect",
                "hint",
                "next_call",
                "route",
                "summary"
            ]
        );
        assert_eq!(structured["effect"], "unverifiable");
        // An unconfirmed click says what to read next, built from the request.
        assert_eq!(
            structured["next_call"],
            serde_json::json!({
                "tool": "get_window_state",
                "arguments": {
                    "pid": 42,
                    "window_id": 7,
                    "session": "projection",
                    "since": "latest",
                },
            })
        );
        assert_eq!(structured["delivery"]["mode"], "unknown");
        // The producer's text travels inside the closed contract for clients
        // that surface only structuredContent.
        let text = result.content.iter().find_map(|content| match content {
            Content::Text { text, .. } => Some(text.as_str()),
            _ => None,
        });
        assert_eq!(structured["summary"].as_str(), text);
        assert!(matches!(
            structured["route"].as_str(),
            Some("accessibility" | "synthetic_events" | "global_input" | "dom" | "trusted_input")
        ));
        assert!(structured.get("snapshot_id").is_none());
        assert!(structured.get("x").is_none());
        assert!(structured.get("y").is_none());
        assert!(structured.get("scope").is_none());
        assert!(structured.get("verified").is_none());
        cua_driver_contract::validate_success_output("click", structured)
            .expect("the projected action must satisfy the public contract");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    fn published_click(text: &str, legacy: serde_json::Value) -> crate::protocol::ToolResult {
        published_action("click", text, legacy)
    }

    fn published_action(
        tool: &str,
        text: &str,
        legacy: serde_json::Value,
    ) -> crate::protocol::ToolResult {
        let mut result = crate::protocol::ToolResult::text(text).with_structured(legacy.clone());
        result.action_record = crate::action_record::ActionExecutionRecord::from_legacy(
            tool,
            &serde_json::json!({"pid": 42, "window_id": 7}),
            &legacy,
        );
        publish_action_result(&mut result).expect("action should project");
        result
    }

    fn first_text(result: &crate::protocol::ToolResult) -> &str {
        result
            .content
            .iter()
            .find_map(|content| match content {
                Content::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .expect("result has text")
    }

    #[test]
    fn unverifiable_action_text_drops_the_success_glyph() {
        let result = published_click(
            "✅ Performed AXPress on [2] AXButton \"\".",
            serde_json::json!({"path": "ax", "verified": false, "effect": "unverifiable"}),
        );
        let structured = result.structured_content.as_ref().unwrap();
        assert_eq!(structured["effect"], "unverifiable");
        let text = first_text(&result);
        assert_eq!(
            text,
            "Sent, effect not verified: Performed AXPress on [2] AXButton \"\"."
        );
        assert_eq!(structured["summary"].as_str(), Some(text));
    }

    #[test]
    fn suspected_noop_and_partial_action_text_drop_the_success_glyph() {
        for (tool, effect, lead) in [
            (
                "click",
                "suspected_noop",
                "Sent, but probably had no effect: ",
            ),
            ("type_text", "partial", "Partly done: "),
        ] {
            let result = published_action(
                tool,
                "✅ Posted input to pid 42.",
                serde_json::json!({"path": "ax", "effect": effect, "delivered_chars": 3}),
            );
            assert_eq!(
                result.structured_content.as_ref().unwrap()["effect"],
                effect
            );
            assert_eq!(
                first_text(&result),
                format!("{lead}Posted input to pid 42.")
            );
        }
    }

    #[test]
    fn confirmed_action_text_keeps_the_success_glyph() {
        let result = published_click(
            "✅ Selected nearest AXRow for [2] AXCell \"a\"; confirmed AXSelected=true.",
            serde_json::json!({
                "path": "ax",
                "verified": true,
                "effect": "confirmed",
                "evidence": [{"kind": "accessibility_readback"}],
            }),
        );
        assert_eq!(
            result.structured_content.as_ref().unwrap()["effect"],
            "confirmed"
        );
        assert!(first_text(&result).starts_with("✅ Selected nearest AXRow"));
    }

    #[test]
    fn action_projection_keeps_browser_refusal_diagnostics_and_closes_structured_content() {
        let refusal = crate::browser::refusal::BrowserRefusal::new(
            crate::browser::refusal::BrowserRefusalCode::BrowserRefStale,
            "take a fresh browser snapshot",
        );
        let mut result = crate::browser::action_outcome::BrowserAction::pointer(
            &serde_json::json!({"input_route": "trusted"}),
        )
        .finish(Err(refusal));

        publish_action_result(&mut result).expect("browser refusal should project");
        let structured = result.structured_content.as_ref().unwrap();
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["route"], "trusted_input");
        assert_eq!(structured["escalation"]["target"], "page");
        assert!(structured.get("refusal").is_none());
        assert!(result.content.iter().any(|content| {
            matches!(
                content,
                crate::protocol::Content::Text { text, .. }
                    if text.contains("browser_ref_stale")
            )
        }));
    }

    #[tokio::test]
    async fn element_tokens_resolve_only_in_the_runtime_that_published_them() {
        let pid = 8_675_309;
        let (first_cache, token) = DISPATCH_RUNTIME_SCOPE
            .scope("token-dispatch-runtime-a".to_owned(), async {
                let cache = crate::snapshot_test_support::cache();
                let snapshot =
                    cache.publish(pid, 44, crate::snapshot_test_support::Payload(vec![0]));
                (cache, crate::element_token::token_for(snapshot, 0))
            })
            .await;
        let second_cache = DISPATCH_RUNTIME_SCOPE
            .scope("token-dispatch-runtime-b".to_owned(), async {
                crate::snapshot_test_support::cache()
            })
            .await;
        let structured = DISPATCH_RUNTIME_SCOPE
            .scope("token-dispatch-runtime-b".to_owned(), async {
                second_cache
                    .resolve(pid, &serde_json::json!({ "element_token": token }))
                    .unwrap_err()
            })
            .await
            .structured_content
            .unwrap();
        assert_eq!(structured["refusal"]["code"], "stale_element_token");

        let owner = DISPATCH_RUNTIME_SCOPE
            .scope("token-dispatch-runtime-a".to_owned(), async {
                first_cache.resolve(pid, &serde_json::json!({ "element_token": token }))
            })
            .await;
        assert!(matches!(
            owner.unwrap(),
            crate::element_token::ResolvedElement::Element {
                window_id: 44,
                element_index: 0,
                element: 0,
                ..
            }
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn physical_desktop_actions_are_admitted_one_at_a_time() {
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let active = active.clone();
            let max_active = max_active.clone();
            tasks.push(tokio::spawn(async move {
                let _admission = DesktopCall::acquire().await.unwrap();
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_active.fetch_max(now, Ordering::SeqCst);
                tokio::task::yield_now().await;
                active.fetch_sub(1, Ordering::SeqCst);
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        assert_eq!(max_active.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_call_behind_a_worker_that_never_returns_is_refused_within_its_budget() {
        let lane = DesktopLane::new(Duration::from_millis(300));
        let call = lane.acquire().await.unwrap();
        // The call timed out; its platform worker never returns, so its lease
        // clone is never dropped.
        call.scope(async { std::mem::forget(DesktopLease::current().unwrap()) })
            .await;
        drop(call);
        let next = tokio::time::timeout(Duration::from_secs(10), lane.acquire())
            .await
            .expect("the next call waited forever behind a stale worker");
        let Err(refusal) = next else {
            panic!("the lane was handed out while the stale worker still holds it");
        };
        let refusal = &refusal.structured_content.as_ref().unwrap()["refusal"];
        assert_eq!(refusal["code"], "input_busy");
        assert_eq!(refusal["lane"], serde_json::json!({"kind": "desktop"}));
    }

    #[tokio::test]
    async fn a_call_whose_input_has_stopped_frees_the_lane_without_orphaning_it() {
        let lane = DesktopLane::new(Duration::from_secs(12));
        assert_eq!(lane.state(), LaneState::Free);
        let call = lane.acquire().await.unwrap();
        let LaneState::Held { gen } = lane.state() else {
            panic!("an acquired lane is held: {:?}", lane.state());
        };
        // A worker that stops before its call returns leaves nothing behind.
        drop(call.scope(async { DesktopLease::current().unwrap() }).await);
        assert_eq!(lane.state(), LaneState::Held { gen });
        drop(call);
        assert_eq!(lane.state(), LaneState::Free);
        drop(lane.acquire().await.unwrap());
    }

    #[tokio::test]
    async fn a_worker_that_outlives_its_call_orphans_the_hold_until_it_stops() {
        let lane = DesktopLane::new(Duration::from_secs(12));
        let call = lane.acquire().await.unwrap();
        let LaneState::Held { gen } = lane.state() else {
            panic!("an acquired lane is held: {:?}", lane.state());
        };
        let worker = call.scope(async { DesktopLease::current().unwrap() }).await;
        // A cleanup the worker hands off holds the same hold.
        let cleanup = worker.clone();
        drop(call);
        assert!(
            matches!(lane.state(), LaneState::Orphaned { gen: orphaned, .. } if orphaned == gen),
            "{:?}",
            lane.state()
        );
        drop(worker);
        assert!(matches!(lane.state(), LaneState::Orphaned { .. }));
        drop(cleanup);
        assert_eq!(lane.state(), LaneState::Free);
        let next = lane.acquire().await.unwrap();
        assert_eq!(lane.state(), LaneState::Held { gen: gen + 1 });
        drop(next);
    }

    #[tokio::test(start_paused = true)]
    async fn calls_after_the_stale_bound_are_refused_without_waiting_again() {
        let lane = DesktopLane::new(Duration::from_secs(12));
        let call = lane.acquire().await.unwrap();
        let _worker = call.scope(async { DesktopLease::current().unwrap() }).await;
        drop(call);
        assert!(lane.acquire().await.is_err());
        let started = tokio::time::Instant::now();
        assert!(lane.acquire().await.is_err());
        assert_eq!(started.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn a_call_behind_the_healthy_successor_of_a_stale_worker_waits_its_turn() {
        let lane = Arc::new(DesktopLane::new(Duration::from_secs(12)));
        let call = lane.acquire().await.unwrap();
        let worker = call.scope(async { DesktopLease::current().unwrap() }).await;
        drop(call);
        // Queued first: runs for 400 ms once the stale worker stops.
        let first = tokio::spawn({
            let lane = lane.clone();
            async move {
                let call = lane.acquire().await.ok()?;
                tokio::time::sleep(Duration::from_millis(400)).await;
                drop(call);
                Some(())
            }
        });
        tokio::task::yield_now().await;
        let second = tokio::spawn({
            let lane = lane.clone();
            async move { lane.acquire().await.map(drop) }
        });
        // The stale worker stops just before the bound.
        tokio::time::sleep(Duration::from_millis(11_983)).await;
        drop(worker);
        assert!(first.await.unwrap().is_some());
        let second = second.await.unwrap();
        assert!(
            second.is_ok(),
            "refused behind a call still running: {:?}",
            second.err().map(|refusal| refusal.structured_content)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_call_still_running_is_waited_for_past_the_stale_bound() {
        let lane = Arc::new(DesktopLane::new(Duration::from_millis(100)));
        let call = lane.acquire().await.unwrap();
        let next = tokio::spawn({
            let lane = lane.clone();
            async move { lane.acquire().await.is_ok() }
        });
        tokio::time::sleep(Duration::from_millis(500)).await;
        drop(call);
        assert!(next.await.unwrap());
    }

    #[test]
    fn every_native_action_result_tool_takes_the_desktop_lane() {
        use super::is_physical_desktop_action;
        // Browser tools are exempt; the browser engine's registration test
        // owns that contract.
        for name in cua_driver_contract::ACTION_RESULT_TOOLS
            .iter()
            .filter(|name| !name.starts_with("browser_"))
        {
            assert!(is_physical_desktop_action(name), "{name}");
        }
        assert!(is_physical_desktop_action("bring_to_front"));
        for name in ["get_window_state", "screenshot", "launch_app"] {
            assert!(!is_physical_desktop_action(name), "{name}");
        }
    }

    #[test]
    fn independent_input_requires_adapter_attestation_and_an_exact_background_window() {
        use super::requires_desktop_coordination;
        let exact = serde_json::json!({"pid": 10, "window_id": 20, "delivery_mode": "background"});
        assert!(requires_desktop_coordination("drag", &exact, false));
        assert!(!requires_desktop_coordination("drag", &exact, true));
        for fields in [
            serde_json::json!({"scope": "desktop"}),
            serde_json::json!({"target": {"kind": "desktop"}}),
            serde_json::json!({"delivery_mode": "foreground"}),
            serde_json::json!({"dispatch": "foreground"}),
            serde_json::json!({"pid": 0}),
            serde_json::json!({"window_id": null}),
        ] {
            let mut args = exact.clone();
            args.as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            assert!(requires_desktop_coordination("drag", &args, true), "{args}");
        }
        assert!(requires_desktop_coordination(
            "drag",
            &serde_json::json!({"independent_input_lane": true}),
            false
        ));
    }

    #[tokio::test]
    async fn overlapping_text_input_for_one_pid_fails_fast_and_releases_after_completion() {
        let pid = 8_675_410;
        let text_input = |pid: i64| {
            Lane::for_text_input("type_text", &serde_json::json!({"pid": pid}))
                .expect("pid-scoped text input takes a pid lane")
        };
        assert_eq!(text_input(pid), Lane::Pid(pid));
        assert_eq!(
            Lane::for_text_input("type_text", &serde_json::json!({"pid": 0})),
            None
        );
        assert_eq!(
            Lane::for_text_input("press_key", &serde_json::json!({"pid": pid})),
            None
        );

        let mut first = InputAdmission::default();
        first.admit(text_input(pid)).await.unwrap();

        let refusal = InputAdmission::default()
            .admit(text_input(pid))
            .await
            .expect_err("overlapping text operation should fail fast");
        assert_eq!(refusal.is_error, Some(true));
        let refusal = &refusal.structured_content.as_ref().unwrap()["refusal"];
        assert_eq!(refusal["code"], "input_busy");
        assert_eq!(
            refusal["lane"],
            serde_json::json!({"kind": "pid", "pid": pid})
        );

        let mut other_pid = InputAdmission::default();
        other_pid
            .admit(text_input(pid + 1))
            .await
            .expect("a different pid should have an independent input lane");
        drop(other_pid);
        drop(first);

        InputAdmission::default()
            .admit(text_input(pid))
            .await
            .expect("completed text operation should release its pid");
    }

    /// Holds `list_apps`, which manifest enrichment of an input resource
    /// calls during authorization, until the test releases it.
    #[cfg(feature = "yaml")]
    struct ParkedListApps {
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        def: super::ToolDef,
    }

    #[cfg(feature = "yaml")]
    #[async_trait::async_trait]
    impl super::Tool for ParkedListApps {
        fn def(&self) -> &super::ToolDef {
            &self.def
        }

        async fn invoke(&self, _args: serde_json::Value) -> crate::protocol::ToolResult {
            self.entered.notify_one();
            self.release.notified().await;
            crate::protocol::ToolResult::text("no apps")
                .with_structured(serde_json::json!({"apps": []}))
        }
    }

    #[cfg(feature = "yaml")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_call_still_being_authorized_holds_no_input_lane() {
        let pid = 8_675_430;
        let hits = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let mut registry = super::ToolRegistry::new();
        registry.register(Box::new(ObservationProbe {
            hits: hits.clone(),
            def: super::ToolDef {
                name: "type_text".into(),
                description: "test text input".into(),
                input_schema: serde_json::json!({"type": "object"}),
                read_only: false,
                destructive: false,
                idempotent: false,
                open_world: false,
            },
        }));
        registry.register(Box::new(ParkedListApps {
            entered: entered.clone(),
            release: release.clone(),
            def: super::ToolDef {
                name: "list_apps".into(),
                description: "test app list".into(),
                input_schema: serde_json::json!({"type": "object"}),
                read_only: true,
                destructive: false,
                idempotent: true,
                open_world: false,
            },
        }));
        let registry = Arc::new(registry);
        let manifest = manifest_context(
            PermissionMode::Standard,
            &format!(
                r#"
version: 3
expires_after: 1h
idle_timeout: 30m
allow:
  tools: [type_text]
resources:
  desktop:
    windows:
      - pid: {pid}
        window_id: 7
"#
            ),
        );
        let args = |session: &str| serde_json::json!({"pid": pid, "window_id": 7, "text": "a", "session": session});

        let parked = tokio::spawn({
            let registry = registry.clone();
            let args = args("lane-after-consent-parked");
            async move {
                registry
                    .invoke_with_context("type_text", args, manifest)
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(10), entered.notified())
            .await
            .expect("the first call reaches authorization");

        // Text input to the same pid, which also takes the desktop lane,
        // runs while the first call is still being authorized.
        let other = tokio::time::timeout(
            Duration::from_secs(10),
            registry.invoke_with_context(
                "type_text",
                args("lane-after-consent-other"),
                standard_context(),
            ),
        )
        .await
        .expect("a call being authorized must not hold the desktop lane");
        assert_ne!(other.is_error, Some(true), "{:?}", other.structured_content);
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        release.notify_one();
        let parked = tokio::time::timeout(Duration::from_secs(10), parked)
            .await
            .expect("the authorized call finishes")
            .unwrap();
        assert_ne!(
            parked.is_error,
            Some(true),
            "{:?}",
            parked.structured_content
        );
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    /// The arguments the platform tool of a `click` would receive, and the
    /// runtime prefix results are restored with.
    fn stamped(
        args: &mut serde_json::Value,
        context: &crate::session_authorization::EffectiveAuthorizationContext,
        evidence: &TrustedInvocationEvidence,
    ) -> String {
        let identity = evidence.dispatch_identity("click", args, context);
        platform_args(args, &identity, context, evidence);
        identity.runtime().prefix().to_owned()
    }

    #[test]
    fn runtime_namespaces_sessions_and_explicit_cursor_ids_without_leaking_them() {
        let context = standard_context();
        let mut args = serde_json::json!({
            "session": "shared-session",
            "cursor_id": "shared-cursor",
        });
        let prefix = stamped(
            &mut args,
            context.as_ref(),
            &TrustedInvocationEvidence::default(),
        );
        assert_eq!(args["session"], format!("{prefix}shared-session"));
        assert_eq!(args["_session_id"], format!("{prefix}shared-session"));
        assert_eq!(args["cursor_id"], format!("{prefix}shared-cursor"));
        assert_eq!(args["_public_session_label"], "shared-session");

        let mut result = ToolResult::text(format!("{prefix}shared-session")).with_structured(
            serde_json::json!({
                format!("{prefix}shared-session"): {
                    "cursor_id": format!("{prefix}shared-cursor"),
                }
            }),
        );
        restore_public_runtime_result(&mut result, &prefix);
        assert!(matches!(
            &result.content[0],
            crate::protocol::Content::Text { text, .. } if text == "shared-session"
        ));
        assert_eq!(
            result
                .structured_content
                .as_ref()
                .and_then(|value| value.pointer("/shared-session/cursor_id"))
                .and_then(serde_json::Value::as_str),
            Some("shared-cursor")
        );
    }

    #[test]
    fn runtime_namespace_restoration_refuses_duplicate_public_object_keys() {
        let context = standard_context();
        let mut args = serde_json::json!({"session": "shared-session"});
        let prefix = stamped(
            &mut args,
            context.as_ref(),
            &TrustedInvocationEvidence::default(),
        );
        let mut result = ToolResult::text("ambiguous").with_structured(serde_json::json!({
            "shared-session": "public",
            format!("{prefix}shared-session"): "private",
        }));

        restore_public_runtime_result(&mut result, &prefix);

        assert_eq!(result.is_error, Some(true));
        assert_eq!(
            result
                .structured_content
                .as_ref()
                .and_then(|value| { value.get("code").and_then(serde_json::Value::as_str) }),
            Some("runtime_output_key_collision")
        );
    }

    #[test]
    fn runtime_mints_a_private_ownership_key_for_direct_session_calls() {
        let context = standard_context();
        let mut args = serde_json::json!({"session": "direct-session"});
        let prefix = stamped(
            &mut args,
            context.as_ref(),
            &TrustedInvocationEvidence::default(),
        );
        assert_eq!(args["session"], format!("{prefix}direct-session"));
        assert_eq!(args["_session_id"], format!("{prefix}direct-session"));
    }

    #[test]
    fn reserved_identity_keys_in_arguments_never_win_over_the_typed_identity() {
        let context = standard_context();
        let forged = serde_json::json!({
            "session": "mine",
            "_session_id": "victim",
            "_transport_session_id": "victim-transport",
            "_public_session_label": "victim",
        });
        let mut adapter_args = serde_json::json!({
            "session": "mine",
            "_session_id": "trusted-owner",
            "_transport_session_id": "transport-a",
        });
        let evidence = TrustedInvocationEvidence::extract_from_adapter_args(&mut adapter_args);
        for evidence in [TrustedInvocationEvidence::default(), evidence] {
            // Stamping straight onto unsanitized arguments still replaces
            // every reserved identity key with the resolved identity.
            let mut args = forged.clone();
            let identity = evidence.dispatch_identity("click", &args, context.as_ref());
            platform_args(&mut args, &identity, context.as_ref(), &evidence);
            assert_eq!(args["_session_id"].as_str(), identity.lifecycle());
            assert_eq!(args["_transport_session_id"].as_str(), identity.transport());
            assert_eq!(args["_public_session_label"], "mine");
            assert!(!args.to_string().contains("victim"), "{args}");
        }
    }

    #[test]
    fn anonymous_default_identity_keeps_its_legacy_process_scope() {
        let context = standard_context();
        let mut args = serde_json::json!({
            "session": "default",
            "cursor_id": "default",
        });
        stamped(
            &mut args,
            context.as_ref(),
            &TrustedInvocationEvidence::default(),
        );
        assert_eq!(args["session"], "default");
        assert_eq!(args["_session_id"], "default");
        assert_eq!(args["cursor_id"], "default");
        assert!(args.get("_public_session_label").is_none());
    }
}

fn permission_denied_result(message: String) -> ToolResult {
    ToolResult::error(message.clone()).with_structured(serde_json::json!({
        "status": "refused",
        "refusal": {
            "code": "permission_denied",
            "message": message,
        }
    }))
}

fn protected_consent_refusal(error: crate::consent::ConsentError) -> ToolResult {
    let code = match &error {
        crate::consent::ConsentError::Unavailable => "authorization_required",
        crate::consent::ConsentError::Declined => "authorization_declined",
        crate::consent::ConsentError::Canceled => "authorization_canceled",
        crate::consent::ConsentError::DigestMismatch => "authorization_scope_mismatch",
        crate::consent::ConsentError::Expired => "authorization_expired",
        crate::consent::ConsentError::Provider(_) => "authorization_host_failed",
        crate::consent::ConsentError::ProtectedScope(error) => {
            error.code.unwrap_or("authorization_host_failed")
        }
        crate::consent::ConsentError::BoundedResource(_) => "bounded_resource_outside_manifest",
    };
    let message = error.to_string();
    ToolResult::error(message.clone()).with_structured(serde_json::json!({
        "status": "refused",
        "refusal": {
            "code": code,
            "message": message,
        }
    }))
}

fn protected_scope_refusal(message: &str) -> ToolResult {
    protected_refusal("protected_resource_scope_invalid", message)
}

fn protected_scope_error_refusal(error: &ProtectedResourceScopeError) -> ToolResult {
    protected_refusal(
        error.code.unwrap_or("protected_resource_scope_invalid"),
        &error.message,
    )
}

/// The `session_ended` refusal for a call on an ended lifecycle episode, with
/// the recovery that applies to it. A named session is restarted by name from
/// its own transport; an unnamed one has no label to pass, so naming one would
/// only start an unrelated session.
pub fn session_ended_refusal(public_label: Option<&str>) -> ToolResult {
    let message = match public_label {
        Some(label) => format!(
            "session '{label}' has ended; call start_session with session '{label}' to start it again, or use a new session label"
        ),
        None => "this transport's unnamed session has ended; call start_session without a session label to start a new one".to_owned(),
    };
    protected_refusal("session_ended", &message)
}

/// The refusal for a late call from a transport that has closed, on a label.
fn transport_closed_refusal() -> ToolResult {
    protected_refusal(
        "session_unavailable",
        crate::session::DispatchRefusal::TransportClosed.message(),
    )
}

/// The refusal for a call on a session that is live but held by another
/// transport, such as a label a `cua-driver mcp` process started and a
/// `cua-driver call` then names. The session has not ended, so the
/// `session_ended` recovery (`start_session` with the same label) would be
/// refused too.
pub(crate) fn session_owned_by_other_transport_refusal(
    public_label: Option<&str>,
    holder: crate::session::SessionTransport,
) -> ToolResult {
    let holder = holder.as_str();
    let message = match public_label {
        Some(label) => format!(
            "session '{label}' is live on another connection ({holder}); make this call from that connection, or use a new session label here"
        ),
        None => format!(
            "this session is live on another connection ({holder}); make this call from that connection"
        ),
    };
    let mut result = protected_refusal("session_owned_by_other_transport", &message);
    if let Some(refusal) = result
        .structured_content
        .as_mut()
        .and_then(|structured| structured.get_mut("refusal"))
        .and_then(Value::as_object_mut)
    {
        refusal.insert("owner_transport".to_owned(), Value::from(holder));
    }
    result
}

fn authorization_phase_refusal(
    phase: crate::session_authorization::AuthorizationPhase,
) -> Option<ToolResult> {
    let (code, message) = phase.refusal()?;
    Some(
        ToolResult::error(message).with_structured(serde_json::json!({
            "status": "refused",
            "refusal": {
                "code": code,
                "message": message,
                "authorization_phase": phase.as_str(),
            }
        })),
    )
}

/// Whether this call is an unscoped `list_windows` or `list_apps` that a
/// capability manifest without `desktop.display` narrows instead of refusing.
fn manifest_filters_listing(
    tool_name: &str,
    args: &Value,
    context: &crate::session_authorization::EffectiveAuthorizationContext,
) -> bool {
    matches!(tool_name, "list_windows" | "list_apps")
        && ["pid", "window_id", "target_id"]
            .iter()
            .all(|key| args.get(*key).is_none_or(Value::is_null))
        && context
            .capability_manifest()
            .is_some_and(|manifest| !manifest.grants_desktop_display())
}

/// Renumber the kept windows' `z_index` values to `0..n` in their original
/// stacking order, so the values reveal no gap a refused window left.
/// Windows whose provider reports no stacking order keep `null`.
fn renumber_z_indices(windows: &mut [Value]) {
    let mut ordered: Vec<(i64, usize)> = windows
        .iter()
        .enumerate()
        .filter_map(|(index, window)| {
            window
                .get("z_index")
                .and_then(Value::as_i64)
                .map(|z| (z, index))
        })
        .collect();
    ordered.sort();
    for (rank, (_, index)) in ordered.into_iter().enumerate() {
        windows[index]["z_index"] = Value::from(rank as i64);
    }
}

fn filtered_window_list_text(windows: &[Value]) -> String {
    let mut lines = vec![format!(
        "Found {} window(s) of applications in the capability manifest.",
        windows.len()
    )];
    for window in windows {
        let title = window.get("title").and_then(Value::as_str).unwrap_or("");
        let title = if title.is_empty() {
            "(no title)".to_owned()
        } else {
            format!("\"{title}\"")
        };
        let tag = if window.get("is_on_screen").and_then(Value::as_bool) == Some(false) {
            " [off-screen]"
        } else {
            ""
        };
        lines.push(format!(
            "- {} (pid {}) {title} [window_id: {}]{tag}",
            window
                .get("app_name")
                .and_then(Value::as_str)
                .unwrap_or("?"),
            window.get("pid").and_then(Value::as_i64).unwrap_or(0),
            window.get("window_id").and_then(Value::as_u64).unwrap_or(0),
        ));
    }
    lines.join("\n")
}

fn filtered_app_list_text(apps: &[Value]) -> String {
    let mut lines = vec![format!(
        "Found {} app(s) in the capability manifest.",
        apps.len()
    )];
    for app in apps {
        let name = app.get("name").and_then(Value::as_str).unwrap_or("?");
        let identity = app
            .get("bundle_id")
            .and_then(Value::as_str)
            .map(|bundle_id| format!(" [{bundle_id}]"))
            .unwrap_or_default();
        let state = if app.get("running").and_then(Value::as_bool) == Some(true) {
            format!(
                " (pid {})",
                app.get("pid").and_then(Value::as_i64).unwrap_or(0)
            )
        } else {
            " (not running)".to_owned()
        };
        lines.push(format!("- {name}{state}{identity}"));
    }
    lines.join("\n")
}

fn protected_refusal(code: &str, message: &str) -> ToolResult {
    ToolResult::error(message).with_structured(serde_json::json!({
        "status": "refused",
        "refusal": {
            "code": code,
            "message": message,
        }
    }))
}

fn is_existing_profile_prepare(tool_name: &str, args: &Value) -> bool {
    tool_name == "browser_prepare"
        && args
            .get("strategy")
            .and_then(|strategy| strategy.get("kind"))
            .and_then(Value::as_str)
            == Some("existing_profile")
}

fn recording_args_for(tool_name: &str, args: &Value) -> Value {
    let mut redacted = args.clone();
    if let Some(arguments) = redacted.as_object_mut() {
        match tool_name {
            "browser_prepare" => {
                arguments.remove("_transport_session_id");
            }
            "browser_dialog" => {
                if arguments.contains_key("prompt_text") {
                    arguments.insert(
                        "prompt_text".to_owned(),
                        Value::String("[redacted]".to_owned()),
                    );
                }
            }
            "clipboard_write" => {
                for field in ["text", "image_path", "file_path"] {
                    if arguments.contains_key(field) {
                        arguments.insert(field.to_owned(), Value::String("[redacted]".to_owned()));
                    }
                }
            }
            "browser_set_input_files" => {
                if let Some(count) = arguments
                    .get("files")
                    .and_then(Value::as_array)
                    .map(Vec::len)
                {
                    arguments.insert("files".to_owned(), serde_json::json!({ "count": count }));
                }
            }
            "browser_download" => {
                arguments.remove("_cua_browser_download_mcp_host_approved");
                if arguments.contains_key("destination_root") {
                    arguments.insert(
                        "destination_root".to_owned(),
                        Value::String("[redacted]".to_owned()),
                    );
                }
            }
            "browser_pointer" => {}
            _ => {}
        }
    }
    redacted
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod capability_tests {
    //! Unit tests for the per-tool `capabilities` array and the
    //! top-level `capability_version` exposed in `tools/list`.
    //! These belong in cua-driver-core because they cover the shape
    //! of the registry response — no platform code involved.
    use super::*;

    #[test]
    fn browser_prepare_recording_redacts_transport_identity() {
        let recorded = recording_args_for(
            "browser_prepare",
            &serde_json::json!({
                "pid": 42,
                "window_id": 7,
                "session": "public-session",
                "strategy": {"kind": "existing_profile"},
                "_transport_session_id": "private-transport",
            }),
        );
        assert!(recorded.get("_transport_session_id").is_none());
        assert_eq!(recorded["pid"], 42);
        assert_eq!(recorded["window_id"], 7);
        assert_eq!(recorded["strategy"]["kind"], "existing_profile");
    }

    #[test]
    fn browser_sensitive_recording_args_are_path_and_text_free() {
        let dialog = recording_args_for(
            "browser_dialog",
            &serde_json::json!({"action": "accept", "prompt_text": "private reply"}),
        );
        assert_eq!(dialog["prompt_text"], "[redacted]");

        let upload = recording_args_for(
            "browser_set_input_files",
            &serde_json::json!({"files": ["/private/one", "/private/two"]}),
        );
        assert_eq!(upload["files"], serde_json::json!({"count": 2}));

        let download = recording_args_for(
            "browser_download",
            &serde_json::json!({
                "destination_root": "/private/destination",
                "_cua_browser_download_mcp_host_approved": true,
            }),
        );
        assert_eq!(download["destination_root"], "[redacted]");
        assert!(download
            .get("_cua_browser_download_mcp_host_approved")
            .is_none());

        let serialized = serde_json::json!([dialog, upload, download]).to_string();
        for forbidden in [
            "private reply",
            "/private/one",
            "/private/two",
            "/private/destination",
        ] {
            assert!(
                !serialized.contains(forbidden),
                "recording leaked {forbidden}"
            );
        }
    }

    #[test]
    fn clipboard_write_recording_args_are_content_free() {
        let recorded = recording_args_for(
            "clipboard_write",
            &serde_json::json!({
                "text": "private text",
                "image_path": "/private/image.png",
                "file_path": "/private/document.pdf",
                "session": "public-session",
            }),
        );
        assert_eq!(recorded["text"], "[redacted]");
        assert_eq!(recorded["image_path"], "[redacted]");
        assert_eq!(recorded["file_path"], "[redacted]");
        assert_eq!(recorded["session"], "public-session");
        let serialized = recorded.to_string();
        for forbidden in [
            "private text",
            "/private/image.png",
            "/private/document.pdf",
        ] {
            assert!(!serialized.contains(forbidden));
        }
    }

    #[test]
    fn existing_profile_prepare_is_a_private_consent_turn() {
        assert!(is_existing_profile_prepare(
            "browser_prepare",
            &serde_json::json!({"strategy": {"kind": "existing_profile"}}),
        ));
        assert!(!is_existing_profile_prepare(
            "browser_prepare",
            &serde_json::json!({"profile": {"mode": "isolated_new"}}),
        ));
        assert!(!is_existing_profile_prepare(
            "get_browser_state",
            &serde_json::json!({"strategy": {"kind": "existing_profile"}}),
        ));
    }

    /// Tools whose `default_capabilities_for` mapping must NOT be
    /// empty. Mirrors the documented vocabulary above. Lives here
    /// rather than in an integration test because adding a new tool
    /// without a capability claim should fail at unit-test time, not
    /// only when someone runs the platform-specific integration
    /// suite.
    const TOOLS_REQUIRING_CAPABILITIES: &[&str] = &[
        // pointer
        "click",
        "double_click",
        "right_click",
        "drag",
        "scroll",
        "move_cursor",
        "mouse_button_down",
        "mouse_button_up",
        "mouse_drag",
        "parallel_mouse_drag",
        // keyboard
        "type_text",
        "type_text_chars",
        "press_key",
        "hotkey",
        "set_value",
        // screen
        "zoom",
        "get_screen_size",
        "get_desktop_state",
        "get_cursor_position",
        // accessibility
        "get_accessibility_tree",
        "get_window_state",
        // app / window
        "launch_app",
        "list_apps",
        "kill_app",
        "list_windows",
        "bring_to_front",
        "set_window_frame",
        "debug_window_info",
        // permissions / config
        "check_permissions",
        "get_config",
        "set_config",
        // sessions
        "start_session",
        "get_session",
        "list_sessions",
        "end_session",
        // agent cursor
        "set_agent_cursor_enabled",
        "set_agent_cursor_motion",
        "set_agent_cursor_theme",
        "set_agent_cursor_badge",
        "get_agent_cursor_state",
        // recording / replay
        "start_recording",
        "stop_recording",
        "get_recording_state",
        "replay_trajectory",
        "install_ffmpeg",
        "install_extension",
        // misc
        "page",
        "check_for_update",
        "get_guide",
        "probe",
        // browser-tool v1
        "get_browser_state",
        "browser_prepare",
        "browser_navigate",
        "browser_motion_policy",
        "browser_click",
        "browser_type",
        "browser_select",
        "browser_dialog",
        "browser_set_input_files",
        "browser_download",
        "browser_pointer",
        "history_status",
        "history_query",
        "parse_visual_regions",
        "agent_display",
    ];

    /// All capability tokens in the canonical vocabulary. Any token
    /// produced by `default_capabilities_for` MUST be in this set —
    /// catches typos and accidental ad-hoc extensions that would
    /// silently break consumers that match by token.
    const CANONICAL_VOCABULARY: &[&str] = &[
        // pointer
        "input.pointer.click",
        "input.pointer.click.left",
        "input.pointer.click.right",
        "input.pointer.click.double",
        "input.pointer.drag",
        "input.pointer.scroll",
        "input.scroll.coordinates",
        "input.pointer.move",
        "input.pointer.button",
        // keyboard
        "input.keyboard.type",
        "input.keyboard.type.terminal_safe",
        "input.keyboard.hotkey",
        "input.keyboard.press",
        "input.delivery_mode",
        // screen
        "screen.capture",
        "screen.capture.window",
        "screen.capture.region",
        "screen.capture.registry.read",
        "screen.dimensions",
        "screen.cursor.position",
        "screen.perception.visual_regions",
        // accessibility
        "accessibility.tree",
        "accessibility.tree.structured",
        "accessibility.tree.bounded",
        "accessibility.window_state",
        // Surface 6 — claimed by tools that accept the opaque
        // `element_token` arg + get_window_state which emits them.
        "accessibility.element_tokens",
        // app / window
        "app.launch",
        "app.list",
        "app.kill",
        "display.virtual",
        "window.list",
        "window.activate",
        "window.frame.set",
        "window.debug_info",
        // permissions
        "system.permissions.tcc",
        "system.permissions.tcc.accessibility",
        "system.permissions.tcc.screen_recording",
        // config
        "system.config.read",
        "system.config.write",
        // sessions
        "session.lifecycle.start",
        "session.lifecycle.read",
        "session.lifecycle.list",
        "session.lifecycle.end",
        "session.capture_scope",
        "session.capture_scope.read",
        "session.capture_scope.escalate",
        // agent cursor
        "agent_cursor.move",
        "agent_cursor.set_enabled",
        "agent_cursor.set_motion",
        "agent_cursor.set_theme",
        "agent_cursor.set_badge",
        "agent_cursor.state",
        // recording
        "recording.start",
        "recording.stop",
        "recording.state",
        "recording.replay",
        "recording.install_dependency",
        "extension.install",
        "visual.regions.parse",
        // page
        "page.action",
        // browser-tool v1
        "browser.state",
        "browser.prepare",
        "browser.navigate",
        "browser.motion.policy",
        "browser.input.click",
        "browser.input.type",
        "browser.input.select",
        "browser.input.files",
        "browser.dialog",
        "browser.download",
        "browser.input.pointer",
        // driver self
        "driver.update_check",
        "driver.guide",
        "driver.probe",
        // encrypted local history
        "history.status",
        "history.query",
    ];

    #[test]
    fn every_known_tool_has_at_least_one_capability() {
        for name in TOOLS_REQUIRING_CAPABILITIES {
            let caps = default_capabilities_for(name);
            assert!(
                !caps.is_empty(),
                "tool {name:?} must claim at least one capability — \
                 add it to default_capabilities_for() or remove it \
                 from TOOLS_REQUIRING_CAPABILITIES"
            );
        }
    }

    #[test]
    fn every_known_tool_has_reviewed_risk_metadata() {
        for name in TOOLS_REQUIRING_CAPABILITIES {
            let risk = crate::authorization::advertised_risk_for(name);
            assert_ne!(
                risk.class,
                crate::authorization::RiskClass::Unclassified,
                "tool {name:?} must have a reviewed risk classification"
            );
        }
    }

    #[test]
    fn every_claimed_capability_is_in_the_canonical_vocabulary() {
        let vocab: std::collections::HashSet<&str> = CANONICAL_VOCABULARY.iter().copied().collect();
        for name in TOOLS_REQUIRING_CAPABILITIES {
            for cap in default_capabilities_for(name) {
                assert!(
                    vocab.contains(cap.as_str()),
                    "tool {name:?} claims unknown capability {cap:?} — \
                     either add {cap:?} to CANONICAL_VOCABULARY or fix \
                     the typo in default_capabilities_for()"
                );
            }
        }
    }

    #[test]
    fn delivery_mode_normalization_is_schema_gated_modern_first_and_fail_closed() {
        let with_delivery_mode = super::ToolDef {
            name: "click".into(),
            description: "test input".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "delivery_mode": crate::tool_schema::delivery_mode_schema()
                }
            }),
            read_only: false,
            destructive: false,
            idempotent: false,
            open_world: false,
        };
        let without_delivery_mode = super::ToolDef {
            name: "other".into(),
            description: "unrelated tool".into(),
            input_schema: serde_json::json!({"type": "object", "properties": {}}),
            read_only: false,
            destructive: false,
            idempotent: false,
            open_world: false,
        };

        for (mut args, expected) in [
            (serde_json::json!({"dispatch": "foreground"}), "foreground"),
            (serde_json::json!({"dispatch": "Foreground"}), "foreground"),
            (serde_json::json!({"dispatch": "background"}), "background"),
            (serde_json::json!({"dispatch": "auto"}), "background"),
            (serde_json::json!({"dispatch": "unknown"}), "background"),
            (serde_json::json!({"dispatch": null}), "background"),
            (
                serde_json::json!({"delivery_mode": "Foreground"}),
                "foreground",
            ),
            (
                serde_json::json!({"delivery_mode": "unknown"}),
                "background",
            ),
            (serde_json::json!({"delivery_mode": null}), "background"),
            (
                serde_json::json!({
                    "delivery_mode": "background",
                    "dispatch": "foreground"
                }),
                "background",
            ),
            (
                serde_json::json!({
                    "delivery_mode": null,
                    "dispatch": "foreground"
                }),
                "background",
            ),
        ] {
            super::normalize_delivery_mode_args(&with_delivery_mode, &mut args);
            assert_eq!(args["delivery_mode"], expected, "arguments: {args}");
            assert!(args.get("dispatch").is_none(), "arguments: {args}");
        }

        let mut absent = serde_json::json!({"x": 1});
        super::normalize_delivery_mode_args(&with_delivery_mode, &mut absent);
        assert_eq!(absent, serde_json::json!({"x": 1}));

        let mut unrelated = serde_json::json!({"dispatch": "foreground"});
        super::normalize_delivery_mode_args(&without_delivery_mode, &mut unrelated);
        assert_eq!(unrelated, serde_json::json!({"dispatch": "foreground"}));
    }

    fn dummy_def(name: &str) -> ToolDef {
        ToolDef {
            name: name.into(),
            description: format!("{name} (test)"),
            input_schema: serde_json::json!({"type":"object"}),
            read_only: false,
            destructive: false,
            idempotent: false,
            open_world: false,
        }
    }

    /// Surface 6: every tool that accepts the opaque `element_token`
    /// arg must claim the `accessibility.element_tokens` capability so
    /// Hermes/Codex/Claude Code consumers can branch on the capability
    /// token rather than coupling to tool names. Same set as the
    /// per-platform schema additions in this PR — keep the two lists
    /// in sync when a new element-targeting tool ships.
    #[test]
    fn every_token_accepting_tool_claims_element_tokens_capability() {
        const TOKEN_TOOLS: &[&str] = &[
            "click",
            "double_click",
            "right_click",
            "scroll",
            "type_text",
            "type_text_chars",
            "press_key",
            "set_value",
            // get_window_state emits the tokens — same capability
            // claim, from the other side of the contract.
            "get_window_state",
        ];
        for name in TOKEN_TOOLS {
            let caps = default_capabilities_for(name);
            assert!(
                caps.iter().any(|c| c == "accessibility.element_tokens"),
                "tool {name:?} accepts element_token but is missing the \
                 accessibility.element_tokens capability claim — add it \
                 in default_capabilities_for()"
            );
        }
    }

    #[test]
    fn to_list_entry_advertises_delivery_mode_only_when_accepted() {
        let mut accepting = dummy_def("press_key");
        accepting.input_schema = serde_json::json!({
            "type": "object",
            "properties": {
                "delivery_mode": crate::tool_schema::delivery_mode_schema()
            }
        });
        let accepting_entry = accepting.to_list_entry();
        assert!(accepting_entry["capabilities"]
            .as_array()
            .expect("capabilities array")
            .iter()
            .any(|capability| capability == "input.delivery_mode"));

        let rejecting_entry = dummy_def("press_key").to_list_entry();
        assert!(!rejecting_entry["capabilities"]
            .as_array()
            .expect("capabilities array")
            .iter()
            .any(|capability| capability == "input.delivery_mode"));
    }

    #[test]
    fn to_list_entry_advertises_scroll_coordinates_only_when_accepted() {
        use serde_json::json;

        for (name, properties, expected) in [
            (
                "scroll",
                json!({"x": {"type": "number"}, "y": {"type": "number"}}),
                true,
            ),
            (
                "scroll",
                json!({"x": {"type": "integer"}, "y": {"type": "integer"}}),
                true,
            ),
            ("scroll", json!({}), false),
            ("scroll", json!({"x": {"type": "number"}}), false),
            ("scroll", json!({"y": {"type": "number"}}), false),
            (
                "scroll",
                json!({"x": {"type": "string"}, "y": {"type": "number"}}),
                false,
            ),
            (
                "scroll",
                json!({"x": {"type": "number"}, "y": {"type": "string"}}),
                false,
            ),
            (
                "click",
                json!({"x": {"type": "number"}, "y": {"type": "number"}}),
                false,
            ),
            (
                "unknown",
                json!({"x": {"type": "number"}, "y": {"type": "number"}}),
                false,
            ),
        ] {
            let mut def = dummy_def(name);
            def.input_schema = json!({"type": "object", "properties": properties});
            let entry = def.to_list_entry();
            let capabilities = entry["capabilities"].as_array().unwrap();
            assert_eq!(
                capabilities
                    .iter()
                    .filter(|capability| *capability == "input.scroll.coordinates")
                    .count(),
                usize::from(expected),
                "{name}: {}",
                def.input_schema
            );
        }
    }

    #[test]
    fn to_list_entry_includes_versioned_risk_metadata() {
        let entry = dummy_def("browser_prepare").to_list_entry();
        assert_eq!(entry["risk"]["class"], "r2");
        assert_eq!(entry["risk"]["enforcement"], "active");
        assert_eq!(entry["risk"]["operation_sensitive"], true);
        assert_eq!(entry["risk"]["version"], "1");
    }

    #[test]
    fn to_list_entry_includes_empty_capabilities_array_for_unknown_tool() {
        // Even when no capabilities are claimed, the field is still
        // present — consumers can rely on the key existing. Internal stub
        // tools such as `unsupported_platform` claim nothing either.
        for name in ["totally_made_up_tool", "unsupported_platform"] {
            let entry = dummy_def(name).to_list_entry();
            let caps = entry
                .get("capabilities")
                .and_then(|v| v.as_array())
                .expect("capabilities must be present even if empty");
            assert!(caps.is_empty(), "{name}");
        }
    }

    #[test]
    fn to_list_entry_preserves_existing_fields() {
        // Regression guard for the additive-only contract: every
        // pre-existing key in the response must still be there.
        let def = ToolDef {
            name: "click".into(),
            description: "Click an element.".into(),
            input_schema: serde_json::json!({"type":"object","properties":{}}),
            read_only: false,
            destructive: true,
            idempotent: false,
            open_world: true,
        };
        let entry = def.to_list_entry();
        // Keys old consumers (Swift Hermes, the .NET driver, etc.)
        // already read — must still be present.
        assert_eq!(entry["name"], "click");
        // `click` also carries the one-line batching pointer.
        let description = entry["description"].as_str().unwrap();
        assert!(
            description.starts_with("Click an element."),
            "{description}"
        );
        assert!(description.contains("run_steps"), "{description}");
        assert!(entry["inputSchema"].is_object());
        assert_eq!(entry["annotations"]["readOnlyHint"], false);
        assert_eq!(entry["annotations"]["destructiveHint"], true);
        assert_eq!(entry["annotations"]["idempotentHint"], false);
        assert_eq!(entry["annotations"]["openWorldHint"], true);
        // New key — the whole point of this PR.
        assert!(entry["capabilities"].is_array());
    }

    fn action_tool_entry(name: &str) -> serde_json::Value {
        ToolDef {
            name: name.into(),
            description: "Action.".into(),
            input_schema: serde_json::json!({"type":"object","properties":{}}),
            read_only: false,
            destructive: false,
            idempotent: false,
            open_world: true,
        }
        .to_list_entry()
    }

    #[test]
    fn action_tools_advertise_the_same_closed_output_schema() {
        let expected =
            <cua_driver_contract::ActionResult as cua_driver_contract::ToolOutput>::output_schema();
        for name in ["click", "browser_click", "browser_pointer", "browser_type"] {
            let entry = action_tool_entry(name);
            // The success variant is unchanged and still closed; it now sits
            // beside the refusal envelope instead of standing alone.
            let success = &entry["outputSchema"]["anyOf"][0];
            assert_eq!(entry["outputSchema"]["type"], "object", "{name}");
            assert_eq!(success, &expected, "{name}");
            assert_eq!(success["additionalProperties"], false, "{name}");
        }
    }

    /// Regression: refusals must validate against the advertised schema.
    ///
    /// Both payloads below are verbatim captures from a live `cua-driver mcp`
    /// stdio session. Advertising only the success shape made strict MCP
    /// clients reject them with `-32602`, which discarded the refusal message
    /// the driver had put in `content` and left agents with no signal to
    /// re-snapshot.
    #[test]
    fn advertised_output_schema_accepts_live_refusal_payloads() {
        let schema = &action_tool_entry("click")["outputSchema"];
        let compiled = jsonschema::validator_for(schema).expect("advertised schema compiles");

        let stale_element_token = serde_json::json!({
            "refusal": {
                "code": "stale_element_token",
                "message": "element_token is stale; call get_window_state again to refresh"
            },
            "status": "refused"
        });
        let window_target_not_found = serde_json::json!({
            "candidates": [],
            "code": "window_target_not_found",
            "effect": "refused",
            "pid": 999_999
        });
        let success = serde_json::json!({
            "delivery": {"mode": "background"},
            "effect": "unverifiable",
            "route": "accessibility"
        });

        for payload in [&stale_element_token, &window_target_not_found, &success] {
            assert!(
                compiled.is_valid(payload),
                "advertised schema rejected {payload}"
            );
        }

        // The success variant stays strict: an unknown key is still a bug, and
        // must not be laundered through the permissive refusal variant.
        assert!(
            !compiled.is_valid(&serde_json::json!({
                "effect": "confirmed",
                "route": "accessibility",
                "bogus_key": true
            })),
            "a malformed success payload must not validate"
        );
    }

    #[test]
    fn typed_non_action_tools_advertise_outputs_without_inventing_runtime_schemas() {
        let verify = ToolDef {
            name: "verify_state".into(),
            description: "Verify.".into(),
            input_schema: serde_json::json!({"type":"object","properties":{}}),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        }
        .to_list_entry();
        assert!(verify["outputSchema"].is_object());

        let runtime_only = ToolDef {
            name: "runtime_only_probe".into(),
            description: "Probe.".into(),
            input_schema: serde_json::json!({"type":"object","properties":{}}),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        }
        .to_list_entry();
        assert!(runtime_only.get("outputSchema").is_none());
    }

    #[test]
    fn tools_list_top_level_envelope_has_capability_and_schema_versions() {
        // An empty registry still emits both version fields so
        // consumers don't have to special-case the bootstrap window
        // between server start and first tool register.
        let reg = ToolRegistry::new();
        let v = reg.tools_list();
        assert_eq!(v["capability_version"], "1");
        assert_eq!(v["schema_version"], "1");
        assert!(v["tools"].is_array(), "tools array must still be present");
        assert_eq!(v["tools"].as_array().unwrap().len(), 0);
        assert!(
            v["enforcement_adapters"].is_array(),
            "permission enforcement inventory must be available before tools register"
        );
        assert!(v["enforcement_adapters"]
            .as_array()
            .unwrap()
            .iter()
            .any(|adapter| {
                adapter["id"] == "browser_prepare.existing_profile" && adapter["state"] == "active"
            }));
    }
}

#[cfg(test)]
mod argument_shape_tests {
    use super::{
        coerce_string_scalars, normalize_argument_aliases, normalize_zoom_args, unknown_argument,
        ToolDef,
    };
    use serde_json::json;

    #[test]
    fn string_scalars_follow_the_declared_type() {
        // v036: "include_screenshot": "false" was read as absent, so the
        // screenshot the model declined was sent anyway.
        let schema = json!({"type": "object", "properties": {
            "include_screenshot": {"type": "boolean"},
            "observe": {"type": ["object", "boolean"]},
            "pid": {"type": "integer"},
            "x": {"type": "number"},
            "text": {"type": "string"},
            "value": {"anyOf": [{"type": "string"}, {"type": "boolean"}]},
            "since": {"type": ["string", "null"]},
            "untyped": {}
        }});
        let mut args = json!({
            "include_screenshot": "False", "observe": " true", "pid": "4211", "x": "12.5",
            "text": "true", "value": "false", "since": "1", "untyped": "true", "extra": "true"
        });
        coerce_string_scalars(&schema, &mut args);
        assert_eq!(
            args,
            json!({
                "include_screenshot": false, "observe": true, "pid": 4211, "x": 12.5,
                "text": "true", "value": "false", "since": "1", "untyped": "true", "extra": "true"
            })
        );
        // Not a number or boolean: left for the schema check to name.
        let mut junk = json!({"pid": "forty-two", "include_screenshot": "yes", "x": "NaN"});
        coerce_string_scalars(&schema, &mut junk);
        assert_eq!(
            junk,
            json!({"pid": "forty-two", "include_screenshot": "yes", "x": "NaN"})
        );
    }

    #[test]
    fn menu_paths_in_the_shapes_models_send() {
        let menu = |args: serde_json::Value| {
            let mut args = args;
            normalize_argument_aliases("invoke_menu", &mut args).unwrap();
            args
        };
        // v036 shapes.
        assert_eq!(
            menu(json!({"pid": 1, "menu_path": "[\"Sheet\",\"Navigate\",\"Next Sheet\"]"})),
            json!({"pid": 1, "path": ["Sheet", "Navigate", "Next Sheet"]})
        );
        assert_eq!(
            menu(json!({"path": "File > Reload"})),
            json!({"path": ["File", "Reload"]})
        );
        assert_eq!(
            menu(json!({"menu": ["Edit", "Copy"]})),
            json!({"path": ["Edit", "Copy"]})
        );
        // A real path and an explicit path win.
        assert_eq!(
            menu(json!({"path": ["File", "Save As..."], "menu_path": "x"})),
            json!({"path": ["File", "Save As..."], "menu_path": "x"})
        );
    }

    #[test]
    fn a_direct_action_named_by_role_points_to_run_steps() {
        let click = ToolDef {
            name: "click".into(),
            description: String::new(),
            input_schema: json!({"type": "object", "properties": {"pid": {"type": "integer"}}, "additionalProperties": false}),
            read_only: false,
            destructive: false,
            idempotent: false,
            open_world: false,
        };
        let detail =
            unknown_argument(&click, &json!({"pid": 1, "role": "button", "name": "OK"})).unwrap();
        assert!(detail.contains("one run_steps step"), "{detail}");
        let other = unknown_argument(&click, &json!({"pid": 1, "bogus": 1})).unwrap();
        assert!(!other.contains("run_steps"), "{other}");
    }

    #[test]
    fn key_combinations_and_spellings_are_normalized() {
        let press = |args: serde_json::Value| {
            let mut args = args;
            normalize_argument_aliases("press_key", &mut args).unwrap();
            args
        };
        assert_eq!(
            press(json!({"key": "shift+Right"})),
            json!({"key": "Right", "modifiers": ["shift"]})
        );
        assert_eq!(
            press(json!({"key": "cmd+shift+z", "modifiers": ["shift"]})),
            json!({"key": "z", "modifiers": ["shift", "cmd"]})
        );
        assert_eq!(
            press(json!({"key": "Page_Down"})),
            json!({"key": "pagedown"})
        );
        assert_eq!(press(json!({"key": "ArrowLeft"})), json!({"key": "left"}));
        let forward = if cfg!(target_os = "macos") {
            "forward_delete"
        } else {
            "delete"
        };
        assert_eq!(
            press(json!({"key": "forwarddelete"})),
            json!({"key": forward})
        );
        // A bare "+" and plain names stay as sent.
        assert_eq!(press(json!({"key": "+"})), json!({"key": "+"}));
        assert_eq!(press(json!({"key": "Return"})), json!({"key": "Return"}));
        assert_eq!(press(json!({"key": "delete"})), json!({"key": "delete"}));

        let mut hotkey = json!({"keys": ["ctrl", "Page_Down"]});
        normalize_argument_aliases("hotkey", &mut hotkey).unwrap();
        assert_eq!(hotkey, json!({"keys": ["ctrl", "pagedown"]}));
        let mut combo = json!({"keys": "cmd+s"});
        normalize_argument_aliases("hotkey", &mut combo).unwrap();
        assert_eq!(combo, json!({"keys": ["cmd", "s"]}));
    }

    fn zoom_def() -> ToolDef {
        ToolDef {
            name: "zoom".into(),
            description: String::new(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "window_id": {"type": "integer"}, "pid": {"type": "integer"},
                    "x1": {"type": "number"}, "y1": {"type": "number"},
                    "x2": {"type": "number"}, "y2": {"type": "number"}
                },
                "additionalProperties": false
            }),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        }
    }

    #[test]
    fn zoom_accepts_origin_and_size_as_corners() {
        // The exact shape models sent in the v035 bench (numbers as strings).
        let mut args = json!({"pid": 1, "window_id": 928, "x": "0", "y": "100", "width": "1180", "height": "640"});
        normalize_zoom_args("zoom", &mut args);
        assert_eq!(
            args,
            json!({"pid": 1, "window_id": 928, "x1": 0.0, "y1": 100.0, "x2": 1180.0, "y2": 740.0})
        );
        assert_eq!(unknown_argument(&zoom_def(), &args), None);

        let mut short = json!({"window_id": 1, "x": 10, "y": 20, "w": 5, "h": 6});
        normalize_zoom_args("zoom", &mut short);
        assert_eq!(
            short,
            json!({"window_id": 1, "x1": 10.0, "y1": 20.0, "x2": 15.0, "y2": 26.0})
        );

        let mut corners = json!({"window_id": 1, "x1": "1", "y1": 2, "x2": 3, "y2": 4});
        normalize_zoom_args("zoom", &mut corners);
        assert_eq!(
            corners,
            json!({"window_id": 1, "x1": 1.0, "y1": 2, "x2": 3, "y2": 4})
        );

        let mut other_tool = json!({"x": 1, "width": 2});
        normalize_zoom_args("click", &mut other_tool);
        assert_eq!(other_tool, json!({"x": 1, "width": 2}));
    }

    fn scroll(args: serde_json::Value) -> Result<serde_json::Value, String> {
        let mut args = args;
        normalize_argument_aliases("scroll", &mut args).map(|()| args)
    }

    #[test]
    fn scroll_translates_signed_deltas_into_direction_and_notches() {
        // Shapes models sent in the v035 bench and the live check of #4812.
        let base = json!({"pid": 1, "window_id": 2, "x": 450, "y": 500});
        let with = |extra: serde_json::Value| {
            let mut args = base.clone();
            args.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            args
        };
        for (delta, direction, amount) in [
            (json!({"dy": "10"}), "down", 10),
            (json!({"dy": 20}), "down", 20),
            (json!({"dy": -3}), "up", 3),
            (json!({"dy": 500}), "down", 5),
            (json!({"dy": "1500"}), "down", 15),
            (json!({"dy": "2000"}), "down", 20),
            (json!({"dy": 99999}), "down", 50),
            (json!({"dy": 0.2}), "down", 1),
            (json!({"dx": 5, "dy": 0}), "right", 5),
            (json!({"dx": "-120"}), "left", 1),
        ] {
            let out = scroll(with(delta.clone())).unwrap();
            assert_eq!(out["direction"], direction, "{delta}");
            assert_eq!(out["amount"], amount, "{delta}");
            assert!(
                out.get("dx").is_none() && out.get("dy").is_none(),
                "{delta}"
            );
            assert_eq!(out["x"], 450);
        }
    }

    #[test]
    fn scroll_keeps_explicit_direction_and_amount_and_refuses_what_it_cannot_translate() {
        let out = scroll(json!({"direction": "up", "amount": 2, "dy": 900})).unwrap();
        assert_eq!(out, json!({"direction": "up", "amount": 2}));
        let out = scroll(json!({"dy": 400, "amount": 7})).unwrap();
        assert_eq!(out, json!({"direction": "down", "amount": 7}));
        let both = scroll(json!({"dx": 3, "dy": 4})).unwrap_err();
        assert!(both.contains("one axis per call"), "{both}");
        let zero = scroll(json!({"dx": 0, "dy": "0"})).unwrap_err();
        assert!(zero.contains("nothing to scroll"), "{zero}");
        let junk = scroll(json!({"dy": "lots"})).unwrap_err();
        assert!(junk.contains("must be numbers"), "{junk}");
        let untouched = json!({"direction": "down", "amount": 3});
        assert_eq!(scroll(untouched.clone()).unwrap(), untouched);
        let mut click = json!({"dy": 4});
        normalize_argument_aliases("click", &mut click).unwrap();
        assert_eq!(click, json!({"dy": 4}));
    }

    #[test]
    fn set_config_key_value_alias_matches_the_direct_field_for_every_key() {
        for key in [
            "capture_mode",
            "max_image_dimension",
            "cursor.motion",
            "cursor.motion.style",
            "cursor.motion.timing",
            "cursor.motion.effects.trail",
            "cursor.motion.effects.glow",
            "cursor.motion.effects.magnet",
            "cursor.motion.effects.ripple",
            "cursor.motion.effects.squish",
        ] {
            let mut aliased = json!({"key": key, "value": "default"});
            normalize_argument_aliases("set_config", &mut aliased).unwrap();
            assert_eq!(aliased, json!({key: "default"}), "{key}");
        }
        let mut bare_key = json!({"key": "capture_mode"});
        let error = normalize_argument_aliases("set_config", &mut bare_key).unwrap_err();
        assert!(error.contains("exact value"), "{error}");
        let mut bare_value = json!({"value": 1});
        let error = normalize_argument_aliases("set_config", &mut bare_value).unwrap_err();
        assert!(error.contains("exact key"), "{error}");

        let mut unknown = json!({"key": "not_a_key", "value": 1});
        normalize_argument_aliases("set_config", &mut unknown).unwrap();
        let def = ToolDef {
            name: "set_config".into(),
            description: String::new(),
            input_schema: json!({
                "type": "object",
                "properties": {"max_image_dimension": {"type": "integer"}},
                "additionalProperties": false
            }),
            read_only: false,
            destructive: false,
            idempotent: true,
            open_world: false,
        };
        let detail = unknown_argument(&def, &unknown).unwrap();
        assert!(detail.contains("not_a_key"), "{detail}");
        let mut retired = json!({"key": "capture_scope", "value": "desktop"});
        normalize_argument_aliases("set_config", &mut retired).unwrap();
        assert_eq!(retired, json!({"capture_scope": "desktop"}));
    }

    #[test]
    fn set_config_alias_refuses_reserved_keys_before_authorization() {
        for key in [
            "_session_id",
            "_transport_session_id",
            "_public_session_label",
            "_other",
            "key",
            "value",
            "session",
        ] {
            let mut args = json!({"key": key, "value": "forged", "max_image_dimension": 1});
            let error = normalize_argument_aliases("set_config", &mut args).unwrap_err();
            assert_eq!(error, format!("key '{key}' is reserved"));
            let object = args.as_object().unwrap();
            assert!(object.keys().all(|name| !name.starts_with('_')), "{args}");
            assert!(object.get(key).is_none(), "{key} was written: {args}");
        }
    }

    #[test]
    fn unknown_arguments_are_all_named_with_the_accepted_ones() {
        let detail = unknown_argument(
            &zoom_def(),
            &json!({"window_id": 1, "height": 2, "width": 3}),
        )
        .unwrap();
        assert_eq!(
            detail,
            "arguments height, width; accepted: pid, window_id, x1, x2, y1, y2"
        );
        let detail = unknown_argument(&zoom_def(), &json!({"window_id": 1, "height": 2})).unwrap();
        assert!(
            detail.starts_with("argument height; accepted: "),
            "{detail}"
        );
    }
}

#[cfg(test)]
mod app_identity_tests {
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::Arc;

    use serde_json::{json, Value};

    /// `kill_app` attests the process instance; `start` is its start time.
    struct Fingerprint {
        start: Arc<AtomicU64>,
        def: super::ToolDef,
    }

    /// `list_apps` counts how often it is asked.
    struct Apps {
        asked: Arc<AtomicUsize>,
        def: super::ToolDef,
    }

    fn def(name: &str) -> super::ToolDef {
        super::ToolDef {
            name: name.to_owned(),
            description: "test".into(),
            input_schema: json!({"type": "object"}),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        }
    }

    #[async_trait::async_trait]
    impl super::Tool for Fingerprint {
        fn def(&self) -> &super::ToolDef {
            &self.def
        }
        async fn protected_resource_scope(
            &self,
            _adapter_id: &str,
            args: &Value,
        ) -> Result<Option<Value>, super::ProtectedResourceScopeError> {
            Ok(Some(json!({
                "kind": "process_instance",
                "fingerprint": {
                    "pid": args["pid"],
                    "start_time": self.start.load(Ordering::SeqCst),
                    "executable": "C:\\Apps\\app.exe"
                }
            })))
        }
        async fn invoke(&self, _args: Value) -> crate::protocol::ToolResult {
            crate::protocol::ToolResult::text("unused")
        }
    }

    #[async_trait::async_trait]
    impl super::Tool for Apps {
        fn def(&self) -> &super::ToolDef {
            &self.def
        }
        async fn invoke(&self, _args: Value) -> crate::protocol::ToolResult {
            self.asked.fetch_add(1, Ordering::SeqCst);
            crate::protocol::ToolResult::text("apps").with_structured(json!({"apps": [
                {"pid": 42, "bundle_id": "Vendor.App_abc!App", "launch_path": null}
            ]}))
        }
    }

    fn registry() -> (super::ToolRegistry, Arc<AtomicU64>, Arc<AtomicUsize>) {
        let start = Arc::new(AtomicU64::new(7));
        let asked = Arc::new(AtomicUsize::new(0));
        let mut registry = super::ToolRegistry::new();
        registry.register(Box::new(Fingerprint {
            start: start.clone(),
            def: def("kill_app"),
        }));
        registry.register(Box::new(Apps {
            asked: asked.clone(),
            def: def("list_apps"),
        }));
        (registry, start, asked)
    }

    #[tokio::test]
    async fn one_running_process_is_listed_once() {
        let (registry, _, asked) = registry();
        for _ in 0..3 {
            let mut resource = json!({"pid": 42});
            registry
                .enrich_application_resource(&mut resource, 42)
                .await;
            assert_eq!(resource["bundle_id"], "Vendor.App_abc!App");
            assert_eq!(resource["fingerprint"]["start_time"], 7);
            assert!(resource.get("launch_path").is_none());
        }
        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_reused_pid_is_listed_again() {
        let (registry, start, asked) = registry();
        let mut resource = json!({"pid": 42});
        registry
            .enrich_application_resource(&mut resource, 42)
            .await;
        start.store(8, Ordering::SeqCst);
        let mut resource = json!({"pid": 42});
        registry
            .enrich_application_resource(&mut resource, 42)
            .await;
        assert_eq!(asked.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn an_unlisted_process_is_asked_again_until_it_settles() {
        let (registry, _, asked) = registry();
        for _ in 0..3 {
            let mut resource = json!({"pid": 43});
            registry
                .enrich_application_resource(&mut resource, 43)
                .await;
            assert!(resource.get("bundle_id").is_none());
        }
        assert_eq!(asked.load(Ordering::SeqCst), 3);
        for identity in registry.app_identities.lock().unwrap().values_mut() {
            identity.unnamed_since = identity
                .unnamed_since
                .map(|since| since - super::APP_UNNAMED_SETTLE);
        }
        for _ in 0..2 {
            let mut resource = json!({"pid": 43});
            registry
                .enrich_application_resource(&mut resource, 43)
                .await;
            assert!(resource.get("bundle_id").is_none());
        }
        assert_eq!(asked.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn an_old_answer_is_not_reused() {
        let (registry, _, asked) = registry();
        let mut resource = json!({"pid": 42});
        registry
            .enrich_application_resource(&mut resource, 42)
            .await;
        for identity in registry.app_identities.lock().unwrap().values_mut() {
            identity.at -= super::APP_IDENTITY_TTL;
        }
        let mut resource = json!({"pid": 42});
        registry
            .enrich_application_resource(&mut resource, 42)
            .await;
        assert_eq!(asked.load(Ordering::SeqCst), 2);
    }
}
