// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Foreground and lock metadata independent of tree snapshots,
//! desktop image transforms, focus leases and the input queue.

use crate::{
    accessibility::Frame,
    driver::{self, Body, Command, Outcome, Request, Session, Source},
    os::{Display, Os, Refusal, RefusalCode},
    policy::Exclusions,
    screen_lock::LockState,
    ActiveContext, ActiveContextInput, CaptureFilter, ScreenLockInput, ScreenLockState,
    ScreenLockStatus,
};
use cua_driver_contract::ToolInput;
use std::sync::Arc;

/// Native evidence. Names such as WM_CLASS instance and process image can
/// also identify a protected app, but need not be exposed to a caller.
#[derive(Default)]
pub struct Frontmost {
    pub context: ActiveContext,
    pub aliases: Vec<String>,
    /// A packaged application inside a native frame owned by a host process.
    pub hosted_pid: Option<u32>,
    pub bounds: Option<Frame>,
}

impl Display {
    /// Choose the monitor containing the largest part of this window in
    /// global OS coordinates. A tie prefers the primary monitor.
    pub fn display_for(&self, bounds: Frame) -> Option<String> {
        let [x, y, width, height] = bounds.sides();
        let mut best = None;
        let mut area = 0.;
        let monitors = self.monitors.as_ref()?;
        for output in monitors.outputs.iter().filter(|m| m.powered) {
            let Some(((ox, oy), (w, h))) = output.frame_origin.zip(output.size) else {
                continue;
            };
            let left = f64::from(monitors.origin.0) + f64::from(ox);
            let top = f64::from(monitors.origin.1) + f64::from(oy);
            let overlap = ((x + width).min(left + f64::from(w)) - x.max(left)).max(0.)
                * ((y + height).min(top + f64::from(h)) - y.max(top)).max(0.);
            if overlap > area || (overlap > 0. && overlap == area && output.primary) {
                best = Some(output.name.clone());
                area = overlap;
            }
        }
        best
    }
}

impl LockState {
    pub fn status(&self) -> ScreenLockStatus {
        let state = match self {
            Self::Locked(_) => ScreenLockState::Locked,
            Self::Unlocked => ScreenLockState::Unlocked,
            Self::Unavailable(_) => ScreenLockState::Unavailable,
            Self::Unknown(_) => ScreenLockState::Unknown,
        };
        ScreenLockStatus {
            state,
            screen_locked: state == ScreenLockState::Locked,
        }
    }
}

impl Frontmost {
    fn redact(mut self, filter: &CaptureFilter) -> ActiveContext {
        let ctx = &mut self.context;
        let names = ctx
            .bundle_id
            .iter()
            .chain(ctx.app_name.iter())
            .chain(&self.aliases);
        ctx.excluded = filter.excludes(ctx.frontmost_pid, names.map(String::as_str))
            || self
                .hosted_pid
                .is_some_and(|pid| filter.exclude_pids.contains(&pid));
        if ctx.excluded || ctx.screen_locked {
            ctx.window_title = None;
            ctx.url_or_document = None;
        }
        self.context
    }
}

/// The only projection of native context into a public result.
pub(crate) fn read<B: Os>(
    os: &B,
    exclusions: Option<&Exclusions>,
) -> Result<ActiveContext, Refusal> {
    let mut front = os.frontmost();
    if let Some(frame) = front.bounds {
        front.context.display_id = os.display().ok().and_then(|d| d.display_for(frame));
    }
    let mut context = if let Some(policy) = exclusions {
        policy.verify()?;
        // A foreground dialog can have a different app identifier from
        // another window of the same process. Use the dispatcher's native
        // evidence, in addition to the names on the foreground window.
        if !policy.filter.exclude_bundle_ids.is_empty() {
            if let Some(pid) = front.context.frontmost_pid {
                front
                    .aliases
                    .extend(os.app_identifiers(pid, front.context.frontmost_window_id));
            }
        }
        front.redact(&policy.filter)
    } else {
        front.context
    };
    // Check the fresh lock state at publication, after the native metadata
    // read. Only a permitted optional document read needs a second fence.
    let lock = os.lock_state();
    if matches!(lock, LockState::Locked(_) | LockState::Unknown(_)) {
        return Ok(ActiveContext {
            screen_locked: lock.status().screen_locked,
            ..Default::default()
        });
    }
    if !context.excluded && context.url_or_document.is_none() {
        if let Some((pid, window)) = context.frontmost_pid.zip(context.frontmost_window_id) {
            context.url_or_document = os.frontmost_document(pid, window);
        }
    }
    if let Some(policy) = exclusions {
        policy.verify()?;
    }
    if context.url_or_document.is_some() {
        let lock = os.lock_state();
        if matches!(lock, LockState::Locked(_) | LockState::Unknown(_)) {
            return Ok(ActiveContext {
                screen_locked: lock.status().screen_locked,
                ..Default::default()
            });
        }
    }
    Ok(context)
}

pub(crate) async fn watch<B: Os>(
    session: &crate::Session<B>,
    input: ScreenLockInput,
) -> Result<ScreenLockStatus, Refusal> {
    use std::time::Duration;
    use tokio::time::Instant;
    input
        .validate()
        .map_err(|e| Refusal::new(RefusalCode::InvalidArguments, e))?;
    let end = Instant::now() + Duration::from_millis(input.timeout_ms.unwrap_or(30_000).into());
    loop {
        let os = session.os.clone();
        let status = crate::desktop_state::spawn_blocking(move || os.lock_state().status())
            .await
            .map_err(Refusal::task)?;
        if input.after != Some(status.state) || Instant::now() >= end {
            return Ok(status);
        }
        if session.life.closed() {
            return Err(Refusal::new(
                RefusalCode::FacilityUnavailable,
                "The session ended during the lock watch",
            ));
        }
        tokio::time::sleep_until(end.min(Instant::now() + Duration::from_millis(100))).await;
    }
}

pub(crate) async fn context<B: Os>(
    os: B,
    policy: Option<Arc<Exclusions>>,
) -> Result<ActiveContext, Refusal> {
    crate::desktop_state::spawn_blocking(move || read(&os, policy.as_deref()))
        .await
        .map_err(Refusal::task)?
}

// Direct core requests use the same session admission, restriction arguments
// and native dispatch as their wire counterparts.
fn command<B: Os, T: ToolInput + serde::Serialize>(input: &T, body: Body<B>) -> Command<B> {
    let args = serde_json::to_value(input).expect("ambient input serializes");
    Command {
        name: T::TOOL_NAME.into(),
        body,
        cursor: crate::cursor_events::Activity::decode(T::TOOL_NAME, &args),
        target: crate::command::Target::from_args(&args),
        source: Source::Wire(args),
        prompts_os_permission: false,
        expected_ui_tree_revision: None,
        read_only: true,
        internal_view: false,
    }
}

fn output<T: serde::de::DeserializeOwned>(outcome: Outcome) -> Result<T, driver::Refusal> {
    let Outcome::Reply(mut reply) = outcome else {
        unreachable!("unexpected ambient response")
    };
    if reply.is_error == Some(true) {
        return Err(reply.into());
    }
    serde_json::from_value(reply.structured_content.take().unwrap_or_default())
        .map_err(|err| crate::protocol::ToolResult::error(err.to_string()).into())
}

impl<B: Os> Request<B> for crate::BrowserWindowTabsInput {
    type Output = crate::BrowserWindowTabs;
    fn command(self) -> Command<B> {
        command(
            &self,
            Body::BrowserTabs(crate::browser::tabs::Command::Read(self)),
        )
    }
    fn output(value: Outcome, _: &Session<B>) -> Result<Self::Output, driver::Refusal> {
        output(value)
    }
}

impl<B: Os> Request<B> for crate::SelectBrowserTabInput {
    type Output = crate::BrowserTabSelection;
    fn command(self) -> Command<B> {
        let mut request = command(
            &self,
            Body::BrowserTabs(crate::browser::tabs::Command::Select(self.clone())),
        );
        request.read_only = false;
        request
    }
    fn output(value: Outcome, _: &Session<B>) -> Result<Self::Output, driver::Refusal> {
        output(value)
    }
}

impl<B: Os> Request<B> for ActiveContextInput {
    type Output = ActiveContext;
    fn command(self) -> Command<B> {
        command(&self, Body::ActiveContext)
    }
    fn output(value: Outcome, _: &Session<B>) -> Result<Self::Output, driver::Refusal> {
        output(value)
    }
}

impl<B: Os> Request<B> for cua_driver_contract::AppDiscoveryInput {
    type Output = cua_driver_contract::AppDiscoveryOutput;
    fn command(self) -> Command<B> {
        command(
            &self,
            Body::Native(crate::engine::NativeCommand::DiscoverApps(self.clone())),
        )
    }
    fn output(value: Outcome, _: &Session<B>) -> Result<Self::Output, driver::Refusal> {
        output(value)
    }
}

impl<B: Os> Request<B> for ScreenLockInput {
    type Output = ScreenLockStatus;
    fn command(self) -> Command<B> {
        command(&self, Body::ScreenLock(self.clone()))
    }
    fn output(value: Outcome, _: &Session<B>) -> Result<Self::Output, driver::Refusal> {
        output(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        os::{Monitor, Monitors},
        Policy,
    };

    #[test]
    fn private_attributes_never_leave_a_protected_foreground_surface() {
        let front = Frontmost {
            context: ActiveContext {
                frontmost_pid: Some(17),
                frontmost_window_id: Some(5),
                app_name: Some("Helper".into()),
                window_title: Some("vault".into()),
                url_or_document: Some("file:///secret".into()),
                ..Default::default()
            },
            aliases: vec!["org.keepassxc.KeePassXC".into()],
            ..Default::default()
        };
        let ctx = front.redact(
            &Policy::parse(r#"{"rules":[],"excluded_apps":{"password_managers":true}}"#)
                .unwrap()
                .excluded_apps,
        );
        assert!(ctx.excluded);
        assert_eq!(ctx.frontmost_pid, Some(17));
        assert_eq!((ctx.window_title, ctx.url_or_document), (None, None));
    }

    #[test]
    fn display_mapping_uses_global_units_and_largest_intersection() {
        let monitor = |name: &str, x, scale| Monitor {
            name: name.into(),
            primary: x > 0,
            scale,
            powered: true,
            frame_origin: Some((x, 0)),
            size: Some((1000, 600)),
        };
        let display = Display {
            width: 2000,
            height: 600,
            unit: "points",
            scale: 1.,
            monitors: Some(Monitors {
                origin: (-1000, -300),
                outputs: vec![monitor("left", 0, 2.), monitor("right", 1000, 1.)],
            }),
        };
        assert_eq!(
            display
                .display_for(Frame::Pixels(-80, -100, 100, 20))
                .as_deref(),
            Some("left")
        );
        assert_eq!(
            display
                .display_for(Frame::Pixels(-50, 0, 100, 20))
                .as_deref(),
            Some("right")
        );
        assert_eq!(display.display_for(Frame::Pixels(1100, 0, 10, 20)), None);
    }
}
