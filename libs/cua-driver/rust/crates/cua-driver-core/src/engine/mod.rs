// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The tool workflows. Each is a function over an
//! [`Os`](crate::os::Os): it parses the call, composes
//! native steps and hands typed values to [`crate::wire`]. No workflow keeps
//! state between calls.

pub mod act;
pub(crate) mod activate;
pub(crate) mod apps;

pub(crate) mod frame;
pub(crate) mod launch;
pub(crate) mod observe;
pub(crate) mod windows;

use crate::{
    action_record::{ActualDelivery, RequestedDelivery},
    browser::ProcessFingerprint,
    driver::Outcome,
    os::*,
    protocol::ToolResult,
    recording::DispatchClick,
};
use observe::{window::WindowRead, DesktopRead};
use std::sync::Arc;
/// A fully decoded native operation. No dispatch metadata lives in its arguments.
pub(crate) enum NativeCommand<B: Os> {
    Click(Input<B, Click>),
    Hover(Input<B, Hover>),
    Drag(Input<B, Drag>),
    Scroll(Input<B, Scroll>),
    Key(Input<B, Key>),
    Text(Input<B, Text>),
    Value(Input<B, String>),
    Menu(Menu),
    Extra(Extra),
    Cursor(CursorCommand),
    Permissions(PermissionRequest),
    Desktop(DesktopRead),
    Window(Box<WindowRead>),
    Apps,
    DiscoverApps(cua_driver_contract::AppDiscoveryInput),
    Windows(WindowFilter),
    Launch(Launch, Option<crate::PreferredApp>),
    Kill(u32),
    Activate(ActivateWindow),
    Frame(cua_driver_contract::SetWindowFrameInput),
}

pub(crate) async fn execute<B: Os>(
    os: &B,
    session: Option<&crate::Session<B>>,
    mut action: NativeCommand<B>,
    click: Option<Arc<DispatchClick>>,
    expected: Option<ProcessFingerprint>,
) -> Result<Outcome, ToolResult> {
    use NativeCommand as N;
    match &mut action {
        N::Drag(i) if i.call.capture_id.is_some() => {
            let admitted = i.admit_pixels(os, false, i.action.path.waypoints()).await?;
            i.action.path = i
                .action
                .path
                .map_points(|(x, y)| admitted.transform.apply(x, y));
            native_point(i, admitted.point());
        }
        N::Hover(i) => bind_point(os, i).await?,
        N::Scroll(i) => bind_point(os, i).await?,
        N::Key(i) => bind_keyboard(os, i).await?,
        N::Text(i) => bind_keyboard(os, i).await?,
        _ => {}
    }
    macro_rules! act {
        ($name:ident,$input:ident) => {
            said(&$input).of(os.$name($input).await)?
        };
    }
    Ok(match action {
        N::Click(mut input) => {
            input.action.recorded = click;
            if let Some(hold) = input.action.hold {
                let session = session
                    .ok_or_else(|| ToolResult::error("A pointer hold requires a session."))?;
                said(&input).of(session.button(input, hold).await)?
            } else {
                act!(click, input)
            }
        }
        N::Hover(input) => act!(hover, input),
        N::Drag(input) => act!(drag, input),
        N::Scroll(input) => act!(scroll, input),
        N::Key(input) => act!(key, input),
        N::Text(input) => act!(type_text, input),
        N::Value(input) => act!(set_value, input),
        N::Menu(m) => {
            let (pid, window, path) = (m.pid, m.window_id, m.path.clone());
            let sent = os.invoke_menu(m).await?;
            let requested = match sent.record.actual_delivery {
                Some(ActualDelivery::Foreground) => RequestedDelivery::Foreground,
                _ => RequestedDelivery::Background,
            };
            Said {
                did: Did::Menu(path),
                place: Place {
                    pid: Some(pid),
                    window: Some(window),
                    ..Place::default()
                },
                requested,
            }
            .of(Ok(sent))?
        }
        N::Extra(c) => {
            let count = match &c {
                Extra::ParallelDrag(d) => d.drags.len(),
                _ => 0,
            };
            Outcome::Extra(count, os.extra(c).await?)
        }
        N::Cursor(c) => Outcome::Cursor(os.cursor(c).await?),
        N::Permissions(r) => Outcome::Permissions(os.permissions(r).await),
        N::Desktop(read) => observe::desktop(os, read).await?,
        N::Window(read) => Outcome::Window(Box::new(observe::window::window(os, *read).await?)),
        N::Activate(a) => Outcome::Activated(activate::bring_to_front(os, a).await?),
        N::Apps => Outcome::Apps(apps::list(os).await?),
        N::DiscoverApps(input) => Outcome::Reply(apps::discover(os, session, input).await?),
        N::Windows(filter) => Outcome::Windows(windows::list(os, filter).await?),
        N::Launch(l, browser) => {
            Outcome::Launched(launch::launch(os, session, l.validate()?, browser).await?)
        }
        N::Kill(pid) => Outcome::Terminated(pid, apps::kill(os, pid, expected).await?),
        N::Frame(f) => {
            let (message, record) = frame::set_frame(os, f).await?;
            Outcome::Frame(message, Box::new(record))
        }
    })
}
/// What a call asked for, kept while the native steps consume it.
struct Said {
    did: Did,
    place: Place,
    requested: RequestedDelivery,
}

fn said<B: Os, T>(input: &Input<B, T>) -> Said
where
    for<'a> Did: From<&'a T>,
{
    Said {
        did: Did::from(&input.action),
        place: input.place(),
        requested: input.call.requested_delivery(),
    }
}

impl Said {
    /// Recording reads the native result before the wire reply is rendered.
    fn of(self, done: Result<DeliveryOutcome, Refusal>) -> Result<Outcome, ToolResult> {
        match done {
            Ok(mut sent) => {
                sent.record.requested_delivery = self.requested;
                Ok(Outcome::Delivered(
                    self.did,
                    self.place,
                    Box::new(sent),
                    self.requested,
                ))
            }
            Err(refusal) => {
                let mut result = ToolResult::from(refusal);
                if let Some(record) = &mut result.action_record {
                    record.requested_delivery = self.requested;
                }
                Err(result)
            }
        }
    }
}

fn native_point<B: Os, T>(input: &mut Input<B, T>, point: (f64, f64)) {
    input.point = Some(point);
    input.call.capture_id = None;
    input.call.pixels = crate::command::Pixels::Native;
}
async fn bind_point<B: Os, T>(os: &B, input: &mut Input<B, T>) -> Result<(), Refusal> {
    if input.call.capture_id.is_some() {
        let admitted = input.admit_pixels(os, false, &[]).await?;
        native_point(input, admitted.point());
    }
    Ok(())
}

async fn bind_keyboard<B: Os, T>(os: &B, input: &mut Input<B, T>) -> Result<(), Refusal> {
    bind_point(os, input).await?;
    // Desktop keyboard APIs act on the focused control. A point mapped
    // from a capture must focus that control before any keys are sent.
    if input.desktop && input.call.pixels == crate::command::Pixels::Native {
        if let Some(click) = input.focus_click(None) {
            click.send(os, FocusClickMode::ForegroundPress).await?;
            input.point = None;
        }
    }
    Ok(())
}
