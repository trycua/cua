// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::*;
use crate::{
    command::{Call, Pixels, Target},
    driver::{Body, Command, Life, Outcome, Refusal, Session, Source},
    os::Os,
    protocol::ToolResult,
    security_prompt::PromptInput,
    session::SessionEndReason,
    tool_args::parse_typed_projection,
};
use futures_util::future::BoxFuture;
use serde_json::Value;
use std::time::Duration;
/// Registered host overrides are subject to the same browser protections.
pub(crate) enum HostBrowser {
    None,
    ExistingProfile,
    Tab(crate::browser::TabTarget),
}

#[async_trait::async_trait]
impl<B: Os> Bound for Session<B> {
    fn retain_call(&self) -> bool {
        self.retain_call()
    }
    fn release_call(&self) {
        self.transition(None, None)
    }
    fn life(&self) -> &Life {
        &self.life
    }
    fn end(&self, reason: SessionEndReason) {
        self.transition(Some(reason), None)
    }
    fn end_idle(&self, ttl: Duration) {
        self.transition(Some(SessionEndReason::IdleTimeout), Some(ttl))
    }
    fn permits_lifecycle(&self, name: &str, args: &Value) -> bool {
        self.restrictions.decision(name, args) == crate::Decision::Allow
    }
    fn recording_active(&self) -> bool {
        self.driver
            .services
            .recording
            .current_state()
            .owner
            .as_deref()
            == Some(self.id())
    }
    async fn invoke(&self, name: &str, args: Value, pixels: Pixels, view: bool) -> ToolResult {
        let mut args = args;
        cua_driver_contract::window_id::normalize_window_id_args(&mut args);
        self.dispatch_call(name, args, pixels, view, None).await
    }
}
impl<B: Os> Session<B> {
    async fn dispatch_call(
        &self,
        name: &str,
        args: Value,
        pixels: Pixels,
        view: bool,
        step_explicit_window: Option<bool>,
    ) -> ToolResult {
        let wait = match crate::desktop_state::Dispatch::current().action_wait(name, &args) {
            Ok(w) => w,
            Err((message, data)) => return ToolResult::error(message).with_structured(data),
        };
        let physical = crate::lanes::is_physical_desktop_action(name);
        let pid = args["pid"].as_u64();
        let work = Box::pin(async {
            let call = crate::post_action_wait::scope(wait, async {
                self.run_command(name, args, pixels, view, step_explicit_window)
                    .await
                    .unwrap_or_else(|e| e)
            });
            let result = if cua_driver_contract::is_desktop_action_result_tool(name) {
                self.driver
                    .services
                    .action_cursor
                    .observe(Some(&self.life.owner), pid, call)
                    .await
            } else {
                call.await
            };
            if physical && result.is_error == Some(true) {
                crate::desktop_state::Dispatch::current().action_failed()
            }
            result
        });
        if physical || name == "run_steps" {
            crate::desktop_state::request(work)
                .await
                .unwrap_or_else(|e| ToolResult::error(e.to_string()))
        } else {
            work.await
        }
    }
}
/// Project a transport result before dropping the call guard. Shaping a
/// window view publishes its revision, so it must finish before teardown.
struct WireRequest<B: Os>(Command<B>);
impl<B: Os> crate::driver::Request<B> for WireRequest<B> {
    type Output = ToolResult;
    fn command(self) -> Command<B> {
        self.0
    }
    fn output(outcome: Outcome, session: &Session<B>) -> Result<ToolResult, Refusal> {
        let read = match &outcome {
            Outcome::Desktop(_) => Some("get_desktop_state"),
            Outcome::Window(_) => Some("get_window_state"),
            _ => None,
        };
        let result = encode(outcome, &session.snapshots.rows);
        if let Some(name) = read {
            session.snapshots.frames.remember(
                name,
                &Value::Null,
                result.structured_content.as_ref(),
            );
        }
        Ok(result)
    }
}
impl<B: Os> Session<B> {
    pub(crate) fn get_def(&self, name: &str) -> Option<&ToolDef> {
        self.driver.services.get_def(name)
    }
    pub(crate) fn observations(&self) -> &dyn crate::observations::ReadLog {
        self.snapshots.rows.as_ref()
    }
    /// Batch arguments have already passed alias, scalar and schema checks.
    /// Resolve the live target only when its step is about to run.
    pub(crate) fn run_step<'a>(
        &'a self,
        name: &'a str,
        args: Value,
        explicit_window_id: bool,
    ) -> BoxFuture<'a, ToolResult> {
        Box::pin(self.dispatch_call(
            name,
            args,
            Pixels::Screenshot,
            false,
            Some(explicit_window_id),
        ))
    }
    async fn run_command(
        &self,
        name: &str,
        mut args: Value,
        pixels: Pixels,
        view: bool,
        step_explicit_window: Option<bool>,
    ) -> Result<ToolResult, ToolResult> {
        let step = step_explicit_window.is_some();
        let d = &self.driver.services;
        if let Some(policy) = self
            .exclusions
            .as_ref()
            .filter(|_| !matches!(name, "stop_recording" | "screen_lock"))
        {
            policy.verify()?;
        }
        let def = d
            .get_def(name)
            .ok_or_else(|| ToolResult::error(format!("Unknown tool: {name}")))?;
        if !step {
            normalize_argument_aliases(name, &mut args).map_err(|detail| {
                ToolResult::error(&detail).with_structured(
                    serde_json::json!({"code":"invalid_arguments","tool":name,"detail":detail}),
                )
            })?;
            coerce_string_scalars(&def.input_schema, &mut args);
        }
        normalize_delivery_mode_args(def, &mut args);
        if name == "browser_prepare" && self.restrictions.bounded() {
            self.restrictions
                .check(name, &args, &Default::default())
                .map_err(|message| protected_refusal("permission_denied", &message))?;
        }

        if let Some(arg) = unknown_argument(def, &args) {
            return Err(
                ToolResult::error(format!("{name}: unknown {arg}")).with_structured(
                    serde_json::json!({"code":"invalid_arguments","tool":name,"detail":arg}),
                ),
            );
        }
        crate::action_target::normalize_action_target(name, &mut args)?;
        let post_verify = if step {
            crate::post_action_verify::PostActionVerify::default()
        } else {
            crate::post_action_verify::take_from_args(name, &mut args)?
        };
        crate::action_target::enforce_delivery_target(name, &args)?;
        let operation = d.operations.get(name).copied();
        // Target resolution can enumerate OS windows. Reject protected destinations first.
        if args["pid"].as_i64() == Some(i64::from(std::process::id())) {
            return Err(protected_refusal(
                "permission_denied",
                "cannot target the authorization process",
            ));
        }
        if let Some(policy) = &self.exclusions {
            let pid = args["pid"]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .filter(|&id| id != 0);
            let window = args["window_id"].as_u64().filter(|&id| id != 0);
            policy.admit_recipient(&self.os, pid, window)?;
        }
        let mut call = Call::decode(
            &args,
            Some(self.id()),
            Some(&self.life.owner),
            PromptInput::for_mode(self.mode),
            pixels,
        );
        if B::PLATFORM == cua_driver_contract::Platform::Macos
            && matches!(operation, Some(Operation::TypeText | Operation::PressKey))
            && args.get("locked_input") == Some(&Value::Bool(true))
        {
            call.explicit_window_id = step_explicit_window.unwrap_or_else(|| {
                args.get("window_id")
                    .and_then(Value::as_u64)
                    .is_some_and(|window| window > 0)
            });
        }
        // A desktop point can disambiguate the target window. Map it before
        // hit-testing. Window points need the resolved id to select a frame.
        let frames = &self.snapshots.frames;
        let captures = &self.snapshots.captures;
        if call.desktop_frame {
            let live = match operation {
                Some(op) => {
                    call.desktop_input_frame(&self.os, op, frames.frame(&args, true))
                        .await?
                }
                None => None,
            };
            frames.map(name, &mut args, live, captures, &mut call)?;
        }
        use crate::wire::Operation::*;
        let mut candidate = match (operation, B::TARGETS) {
            (
                Some(
                    op
                    @ (Activate | Click | Hover | Drag | TypeText | PressKey | SetValue | Scroll),
                ),
                Some(lookups),
            ) => {
                lookups
                    .resolve(
                        &mut args,
                        &self.snapshots.rows,
                        matches!(op, TypeText | PressKey),
                    )
                    .await?
            }
            _ => None,
        };
        if !call.desktop_frame {
            frames.map(name, &mut args, None, captures, &mut call)?;
        }
        let decode = || {
            let body = if let Some(op) = operation {
                Body::Native(super::decode(
                    &self.os,
                    op,
                    args.clone(),
                    call.clone(),
                    &self.snapshots.frames,
                )?)
            } else if d.host.contains_key(name) {
                if matches!(name, "get_window_state" | "get_desktop_state")
                    && args.get("capture_filter").is_some()
                {
                    return Err(crate::CaptureFilter::unavailable(
                        "The registered handler cannot enforce a capture filter",
                    )
                    .into());
                }
                let browser = match name {
                    "browser_prepare"
                        if args.pointer("/strategy/kind").and_then(Value::as_str)
                            == Some("existing_profile") =>
                    {
                        HostBrowser::ExistingProfile
                    }
                    "browser_cdp" if self.restrictions.bounded() => {
                        HostBrowser::Tab(crate::browser::TabTarget::for_host(&args))
                    }
                    _ => HostBrowser::None,
                };
                Body::Host(call.clone(), browser)
            } else {
                match name {
                    "active_context" => Body::ActiveContext,
                    "browser_window_tabs" => Body::BrowserTabs(
                        crate::browser::tabs::Command::Read(parse_typed_projection(name, &args)?),
                    ),
                    "select_browser_tab" => Body::BrowserTabs(
                        crate::browser::tabs::Command::Select(parse_typed_projection(name, &args)?),
                    ),
                    "screen_lock" => Body::ScreenLock(parse_typed_projection(name, &args)?),
                    "clipboard_read" => Body::Read(parse_typed_projection(name, &args)?),
                    "clipboard_write" => Body::Write(parse_typed_projection(name, &args)?),
                    "get_config" | "set_config" => Body::Config(name == "get_config"),
                    "health_report" => {
                        Body::Health(crate::health_report::HealthQuery::parse(&args))
                    }
                    "start_recording" => Body::Start(crate::recording::tools::parse_start(&args)?),
                    "stop_recording" => Body::Stop,
                    "get_recording_state" => Body::Recording,
                    "parse_visual_regions" => {
                        let binding = self
                            .snapshots
                            .captures
                            .session_binding(Some(self.id()))
                            .map_err(|e| ToolResult::error(format!("{e:?}")))?;
                        Body::Perceive(parse_typed_projection(name, &args)?, binding)
                    }
                    "get_browser_state" | "browser_prepare" | "browser_cdp" => {
                        if self.life.label.as_deref().is_none_or(|l| l == "default") {
                            return Err(ToolResult::error(
                                "Browser targets require a named session",
                            ));
                        }
                        Body::Browser(crate::browser::BrowserCommand::decode(
                            name,
                            &args,
                            self.id(),
                            &self.life.owner,
                            self.mode,
                            self.restrictions.clone(),
                            d.provider.is_some(),
                        )?)
                    }
                    "run_steps" => Body::Steps(crate::batch_tools::parse(self, &args)?),
                    _ => return Err(ToolResult::error("Unsupported operation")),
                }
            };
            let mut target = Target::from_args(&args);
            target.prompt = body.prompt();
            let command = Command {
                name: name.into(),
                body,
                target,
                prompts_os_permission: name == "check_permissions" && args["prompt"] == true,
                expected_ui_tree_revision: crate::ui_tree_revision::parse(name, &args)
                    .map_err(Box::new)
                    .transpose(),
                cursor: crate::cursor_events::Activity::decode(name, &args),
                source: Source::Wire(args.clone()),
                read_only: def.read_only,
                internal_view: view,
            };
            let verify_target = (!step && post_verify.requested()).then(|| {
                let window = command.window().or_else(|| {
                    candidate
                        .as_ref()
                        .map(|c| c.window_id)
                        .filter(|&id| id != 0)
                });
                (command.resolved_pid(), window, command.target.snapshot)
            });
            Ok((command, verify_target))
        };
        let (command, mut verify_target) = decode()?;
        let attach = command.existing_profile();
        let mut outcome = Box::pin(self.run(WireRequest(command))).await;
        if let (Err(Refusal::NeedsConsent(prompt)), Some(provider)) = (&outcome, &d.provider) {
            self.grant(prompt.ask(provider.as_ref()).await.map_err(|e| {
                if attach {
                    protected_refusal(
                        "browser_consent_required",
                        "existing-profile authorization was not granted",
                    )
                } else {
                    e
                }
            })?)
            .map_err(|e| refusal(e, self.life.label.as_deref()))?;
            let (retry, target) = decode()?;
            verify_target = target;
            outcome = Box::pin(self.run(WireRequest(retry))).await;
        }
        let mut result = outcome.map_err(|e| refusal(e, self.life.label.as_deref()))?;
        if result.is_error != Some(true) && result.action_record.is_some() {
            // Internal steps consume the record directly. Never serialize an
            // action and parse it back just to extract its commit status.
            if step {
                reply::checked_action(&result)
                    .map_err(|e| output_mismatch(name, "action_outcome_mismatch", e))?;
            } else {
                if let Some(resolved) = candidate.take_if(|_| verify_target.is_some()) {
                    result = crate::window_target::note_resolved_window(result, &resolved);
                }
                publish_action_result(&mut result)
                    .map_err(|e| output_mismatch(name, "action_outcome_mismatch", e))?
            }
        }
        if result.is_error != Some(true) && !(step && result.action_record.is_some()) {
            if let Some(content) = &result.structured_content {
                cua_driver_contract::validate_success_output(name, content.clone())
                    .map_err(|e| output_mismatch(name, "typed_output_mismatch", e.to_string()))?;
            }
        }
        if let Some(candidate) = candidate {
            result = crate::window_target::note_resolved_window(result, &candidate)
        }
        if let Some((mut pid, mut window, snapshot)) =
            verify_target.filter(|_| result.is_error != Some(true))
        {
            if let Some((owner, id)) = snapshot
                .filter(|_| pid.is_none() || window.is_none())
                .and_then(|snap| self.observations().window_of(snap))
                .filter(|&(owner, id)| {
                    owner > 0
                        && id != 0
                        && pid.is_none_or(|p| p == owner as u32)
                        && window.is_none_or(|w| w == id)
                })
            {
                pid = Some(owner as u32);
                window = Some(id);
            }
            crate::post_action_verify::attach(
                self,
                post_verify,
                call.desktop_scope,
                call.display_id(),
                args.get("session")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty()),
                pid,
                window,
                &mut result,
            )
            .await;
        }
        Ok(result)
    }
}
fn output_mismatch(name: &str, code: &str, detail: String) -> ToolResult {
    ToolResult::error(format!("Unexpected output from {name}. The operation may have executed. Verify state before retrying. {detail}")).with_structured(serde_json::json!({"code":code,"tool":name,"detail":detail,"execution_state":"unknown"}))
}
fn refusal(error: Refusal, label: Option<&str>) -> ToolResult {
    match error {
        Refusal::SessionEnded => session_ended_refusal(label),
        Refusal::NeedsConsent(_) => protected_refusal(
            "authorization_required",
            "this operation requires host approval",
        ),
        Refusal::Denied(message) => protected_refusal("permission_denied", &message),
        Refusal::Failed(e) => *e,
    }
}
pub(crate) fn encode<S: crate::observations::SnapshotPayload>(
    out: Outcome,
    rows: &crate::observations::Observations<S>,
) -> ToolResult {
    match out {
        Outcome::Batch(batch) => batch.render(),
        Outcome::Activated(done) => activation(done),
        Outcome::Windows(windows) => window_list(windows),
        Outcome::Extra(count, answer) => crate::wire::extra::answer(count, answer),
        Outcome::Frame(message, record) => ToolResult::text(message).with_action_record(*record),
        Outcome::Display(d) => display(d),
        Outcome::Pointer(p) => pointer(p),
        Outcome::Window(data) => {
            crate::blocking::run_blocking_section(|| observe::window_response(*data, rows))
        }
        Outcome::Desktop(data) => desktop_image(*data),
        Outcome::Delivered(d, p, o, r) => delivered(&d, &p, *o, r),
        Outcome::Health(report) => health_result(&report),
        Outcome::Apps(apps) => app_list(apps),
        Outcome::Launched(l) => launched(l),
        Outcome::Terminated(p, t) => terminated(p, t),
        Outcome::Cursor(a) => cursor(a),
        Outcome::Permissions(p) => p.into(),
        Outcome::Reply(r) => r,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        action_record::RequestedDelivery,
        lanes,
        screen_lock::{admit, LockScope, LockState},
        wire::Operation,
    };
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    #[tokio::test]
    async fn guards_see_the_normalized_window_before_revision_refusals() {
        let mut wire = Wire::new();
        wire.mode = crate::restrictions::PermissionMode::Standard;
        let probes = Arc::new(Mutex::new(Vec::new()));
        let locks = probes.clone();
        wire.lock_probe = Some(Arc::new(move |scope| {
            assert_eq!(*scope, LockScope::TargetBoundInput);
            locks.lock().unwrap().push("lock");
            Ok(())
        }));
        let prompts = probes.clone();
        wire.prompt_probe = Some(Arc::new(move |target| {
            assert_eq!((target.pid, target.window_id), (Some(42), Some(7)));
            assert_eq!(target.delivery, Some(RequestedDelivery::Background));
            prompts.lock().unwrap().push("prompt");
            Ok(())
        }));
        wire.register_handler(
            Operation::Click.definition(cua_driver_contract::Platform::Linux),
            |_| async { panic!("stale or invalid revision reached dispatch") },
        );
        let click = |revision| {
            wire.invoke(
                "click",
                json!({
                    "target":{"kind":"window","pid":42,"window_id":7},
                    "delivery_mode":"BACKGROUND","x":1,"y":2,"ui_tree_revision":revision
                }),
            )
        };
        let invalid = click(json!(-1)).await.structured_content.unwrap();
        assert_eq!(invalid["code"], "invalid_arguments");
        let stale = click(json!(1)).await.structured_content.unwrap();
        assert_eq!(stale["refusal"]["code"], "stale_revision");
        assert_eq!(stale["refusal"]["reason"], "no_revision");
        assert_eq!(
            *probes.lock().unwrap(),
            ["lock", "prompt", "lock", "prompt"]
        );
    }

    #[tokio::test]
    async fn read_only_state_tools_probe_lock_with_capture_scope() {
        let mut wire = Wire::new();
        wire.mode = crate::restrictions::PermissionMode::Standard;
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_probe = Arc::clone(&seen);
        wire.lock_probe = Some(Arc::new(move |&scope| {
            seen_probe.lock().unwrap().push(scope);
            admit(scope, &LockState::Unknown("probe stalled".into()), None)
                .map_err(crate::os::Refusal::from)
        }));
        for op in [
            Operation::Window,
            Operation::Desktop,
            Operation::WindowReport,
            Operation::Scroll,
        ] {
            wire.register_handler(
                op.definition(cua_driver_contract::Platform::Macos),
                |_| async { ToolResult::text("ok") },
            );
        }

        for (name, args) in [
            ("get_window_state", json!({"pid": 42, "window_id": 7})),
            ("get_desktop_state", json!({})),
            ("debug_window_info", json!({"pid": 42})),
        ] {
            let result = wire.invoke(name, args).await;
            assert_ne!(result.is_error, Some(true), "{name}: {result:?}");
        }
        let scroll = wire
            .invoke(
                "scroll",
                json!({"pid": 42, "window_id": 7, "direction": "down"}),
            )
            .await;
        assert_eq!(scroll.is_error, Some(true));
        let structured = scroll.structured_content.unwrap();
        assert_eq!(structured["code"], "foreground_unavailable");
        assert_ne!(structured["code"], "screen_locked");

        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                LockScope::Capture,
                LockScope::Capture,
                LockScope::Capture,
                LockScope::TargetBoundInput,
            ]
        );
    }

    #[test]
    fn only_exact_background_windows_can_use_an_independent_lane() {
        let args = json!({"pid":42, "window_id":7, "drags":[{"window_id":12}]});
        let target = Target::from_args(&args);
        assert!(target.addresses_window(7) && target.addresses_window(12));
        assert!(!target.addresses_window(9));
        assert_eq!(
            lanes::Lane::for_text_input("type_text", target.pid, target.window_id),
            Some(lanes::Lane::Pid(42, 7))
        );
        assert_eq!(
            lanes::Lane::for_text_input("type_text", target.pid, None),
            Some(lanes::Lane::Pid(42, 0))
        );
        assert!(!lanes::requires_desktop_coordination("drag", &target, true));
        assert!(lanes::requires_desktop_coordination("drag", &target, false));
        for (key, value) in [
            ("delivery_mode", json!("foreground")),
            ("window_id", json!(0)),
            ("scope", json!("desktop")),
        ] {
            let mut args = args.clone();
            args[key] = value;
            assert!(lanes::requires_desktop_coordination(
                "drag",
                &Target::from_args(&args),
                true
            ));
        }
    }
}
