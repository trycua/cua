// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::*;
use crate::{
    command::{Call, Pixels},
    driver::{Backend, Body, Command, Life, Outcome, Refusal, Session},
    protocol::ToolResult,
    security_prompt::PromptInput,
    session::SessionEndReason,
    tool_args::parse_typed_projection,
};
use futures_util::future::BoxFuture;
use serde_json::Value;
use std::time::Duration;
#[async_trait::async_trait]
impl<B: Backend> Bound for Session<B> {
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
        self.driver.recording.current_state().owner.as_deref() == Some(self.id())
    }
    async fn invoke(&self, name: &str, args: Value, pixels: Pixels, view: bool) -> ToolResult {
        let mut args = args;
        cua_driver_contract::window_id::normalize_window_id_args(&mut args);
        self.dispatch_call(name, args, pixels, view, false).await
    }
}
impl<B: Backend> Session<B> {
    async fn dispatch_call(
        &self,
        name: &str,
        args: Value,
        pixels: Pixels,
        view: bool,
        step: bool,
    ) -> ToolResult {
        let wait = match crate::desktop_state::Dispatch::current().action_wait(name, &args) {
            Ok(w) => w,
            Err((message, data)) => return ToolResult::error(message).with_structured(data),
        };
        let physical = crate::lanes::is_physical_desktop_action(name);
        let pid = args["pid"].as_u64();
        let work = Box::pin(async {
            let call = crate::post_action_wait::scope(wait, async {
                self.run_command(name, args, pixels, view, step)
                    .await
                    .unwrap_or_else(|e| e)
            });
            let result = if cua_driver_contract::is_desktop_action_result_tool(name) {
                self.driver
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
struct WireRequest<B: Backend>(Command<B>);
impl<B: Backend> crate::driver::Request<B> for WireRequest<B> {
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
impl<B: Backend> Session<B> {
    pub(crate) fn get_def(&self, name: &str) -> Option<&ToolDef> {
        self.driver.get_def(name)
    }
    pub(crate) fn observations(&self) -> &dyn crate::observations::ReadLog {
        self.snapshots.rows.as_ref()
    }
    /// Batch arguments have already passed alias, scalar and schema checks.
    /// Resolve the live target only when its step is about to run.
    pub(crate) fn run_step<'a>(&'a self, name: &'a str, args: Value) -> BoxFuture<'a, ToolResult> {
        Box::pin(self.dispatch_call(name, args, Pixels::Screenshot, false, true))
    }
    async fn run_command(
        &self,
        name: &str,
        mut args: Value,
        pixels: Pixels,
        view: bool,
        step: bool,
    ) -> Result<ToolResult, ToolResult> {
        let d = &self.driver;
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
        if name == "browser_prepare"
            && self.restrictions.bounded()
            && self.restrictions.decision(name, &args) == crate::restrictions::Decision::Deny
        {
            return Err(protected_refusal(
                "permission_denied",
                "outside capability manifest",
            ));
        }

        if let Some(arg) = unknown_argument(def, &args) {
            return Err(
                ToolResult::error(format!("{name}: unknown {arg}")).with_structured(
                    serde_json::json!({"code":"invalid_arguments","tool":name,"detail":arg}),
                ),
            );
        }
        crate::action_target::normalize_action_target(name, &mut args)?;
        crate::action_target::enforce_delivery_target(name, &args)?;
        let operation = d.operations.get(name).copied();
        // Target resolution can enumerate OS windows. Reject protected destinations first.
        if args["pid"].as_i64() == Some(i64::from(std::process::id())) {
            return Err(protected_refusal(
                "permission_denied",
                "cannot target the authorization process",
            ));
        }
        let candidate = match operation.and_then(|op| self.os.resolver_for(op)) {
            Some(resolve) => resolve.resolve(&mut args).await?,
            None => None,
        };
        let mut call = Call::decode(
            &args,
            Some(self.id()),
            Some(&self.life.owner),
            PromptInput::for_mode(self.mode),
            pixels,
        );
        self.snapshots.frames.map(
            name,
            &mut args,
            self.id(),
            &self.snapshots.captures,
            &mut call,
        )?;
        let decode = || {
            let body = if let Some(op) = operation {
                Body::Native(self.os.decode(op, args.clone(), call.clone())?)
            } else if d.host.contains_key(name) {
                Body::Host(call.clone())
            } else {
                match name {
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
            Ok(Command {
                name: name.into(),
                body,
                args: args.clone(),
                read_only: def.read_only,
                internal_view: view,
            })
        };
        let mut outcome = Box::pin(self.run(WireRequest(decode()?))).await;
        if let (Err(Refusal::NeedsConsent(prompt)), Some(provider)) = (&outcome, &d.provider) {
            self.grant(prompt.ask(provider.as_ref()).await.map_err(|e| {
                if is_existing_profile_prepare(name, &args) {
                    protected_refusal(
                        "browser_consent_required",
                        "existing-profile authorization was not granted",
                    )
                } else {
                    e
                }
            })?)
            .map_err(|e| refusal(e, self.life.label.as_deref()))?;
            outcome = Box::pin(self.run(WireRequest(decode()?))).await;
        }
        let mut result = outcome.map_err(|e| refusal(e, self.life.label.as_deref()))?;
        if result.action_record.is_none() && d.host.contains_key(name) {
            result.action_record = crate::action_record::ActionExecutionRecord::from_legacy(
                name,
                &args,
                result.structured_content.as_ref().unwrap_or(&Value::Null),
            );
        }
        if result.is_error != Some(true) && result.action_record.is_some() {
            // Internal steps consume the record directly. Never serialize an
            // action and parse it back just to extract its commit status.
            if step {
                reply::checked_action(&result)
                    .map_err(|e| output_mismatch(name, "action_outcome_mismatch", e))?;
            } else {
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
        Outcome::Extra(count, answer) => crate::engine::extra::answer(count, answer),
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
