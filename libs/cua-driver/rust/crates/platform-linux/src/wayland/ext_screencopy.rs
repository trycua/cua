// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Output capture via `ext-image-copy-capture-v1` (staging protocol).
//!
//! The wlroots `zwlr_screencopy_manager_v1` capture path in [`super::capture`] works
//! on wlroots compositors (sway, labwc) but is missing from compositors
//! that don't speak wlroots protocols (GNOME mutter, KDE Plasma <6.2).
//! The staging `ext-image-copy-capture-v1` protocol replaces wlr-screencopy
//! across the ecosystem — sway 1.10+, labwc 0.8+, hyprland 0.45+, KDE
//! Plasma 6.2+, GNOME mutter 47+ all implement it. niri (26.04) does not; it
//! keeps wlr-screencopy.
//!
//! This module captures the FIRST `wl_output` advertised by the compositor
//! via the chain:
//!   ext_output_image_capture_source_manager_v1.create_source(wl_output)
//!     → ext_image_copy_capture_manager_v1.create_session(source, options)
//!     → session emits buffer_size + done
//!     → allocate wl_shm pool + wl_buffer matching the size/format
//!     → session.create_frame() → frame.attach_buffer(buffer) → frame.capture()
//!     → frame emits ready (success) or failed (error)
//!     → read the ready buffer and release it
//!
//! [`screenshot_toplevel`] copies one window the same way, from an
//! `ext_foreign_toplevel_image_capture_source_manager_v1` source built on
//! the `ext_foreign_toplevel_handle_v1` whose stable identifier
//! [`super::ext_toplevel`] issued the window_id for.

use cua_driver_core::image_utils::RgbaFrame;
use std::time::Duration;

use super::connection::{client_state, exposed, ignore_events, Client, Global, Globals};

use wayland_client::{
    event_created_child,
    protocol::{
        wl_buffer::WlBuffer,
        wl_output::WlOutput,
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
    },
    Connection, Dispatch, Proxy, QueueHandle,
};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::{
    ext_foreign_toplevel_handle_v1::{self, ExtForeignToplevelHandleV1},
    ext_foreign_toplevel_list_v1::{self, ExtForeignToplevelListV1, EVT_TOPLEVEL_OPCODE},
};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1,
    ext_image_capture_source_v1::ExtImageCaptureSourceV1,
    ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1},
    ext_image_copy_capture_manager_v1::{self, ExtImageCopyCaptureManagerV1},
    ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1},
};

#[derive(Default)]
struct CapState {
    /// Bind the toplevel list and its source manager instead of an output.
    toplevel_capture: bool,
    output: Option<WlOutput>,
    source_mgr: Option<ExtOutputImageCaptureSourceManagerV1>,
    toplevel_list: Option<ExtForeignToplevelListV1>,
    toplevel_source_mgr: Option<ExtForeignToplevelImageCaptureSourceManagerV1>,
    toplevels: Vec<(ExtForeignToplevelHandleV1, String)>,
    copy_mgr: Option<ExtImageCopyCaptureManagerV1>,
    shm: Option<WlShm>,
    // Buffer specs reported by the session before we allocate.
    fmt: Option<wl_shm::Format>,
    width: u32,
    height: u32,
    done: bool,
    stopped: bool,
    frame: FrameOutcome,
}

/// The one frame's outcome. A failure is final: a later `ready` never
/// clears it, and a later `failed` replaces its reason.
#[derive(Debug, Default, PartialEq)]
enum FrameOutcome {
    #[default]
    Pending,
    Ready,
    Failed(Option<u32>),
}

impl FrameOutcome {
    fn record(&mut self, event: ext_image_copy_capture_frame_v1::Event) {
        use ext_image_copy_capture_frame_v1::Event as Ev;
        match event {
            Ev::Ready if *self == Self::Pending => *self = Self::Ready,
            Ev::Failed { reason } => {
                *self = Self::Failed(reason.into_result().ok().map(|r| r as u32));
            }
            _ => {}
        }
    }

    fn finish(&self, stopped: bool) -> anyhow::Result<()> {
        match self {
            Self::Ready => Ok(()),
            Self::Failed(reason) => {
                anyhow::bail!("ext-image-copy-capture frame failed (reason={reason:?})")
            }
            Self::Pending if stopped => {
                anyhow::bail!("ext-image-copy-capture session stopped before the frame was ready")
            }
            Self::Pending => {
                anyhow::bail!("ext-image-copy-capture frame timed out without ready event")
            }
        }
    }
}

/// Capture the first `wl_output`. The dispatcher can try the portal when
/// the compositor does not expose this protocol.
pub(super) fn capture_output() -> anyhow::Result<RgbaFrame> {
    let mut client = Client::open(Connection::connect_to_env()?, CapState::default(), None)?;
    client.roundtrips(3, None)?;

    let output = client
        .state
        .output
        .clone()
        .ok_or_else(|| anyhow::anyhow!("compositor exposed no wl_output"))?;
    let source_mgr = exposed(&client.state.source_mgr)?;
    let source: ExtImageCaptureSourceV1 = source_mgr.create_source(&output, &client.qh(), ());
    copy_source(&mut client, source, None)?.into_rgba()
}

/// Capture the toplevel whose `ext_foreign_toplevel_handle_v1` carries
/// `identifier` and return its RGBA pixels. The compositor copies that window's
/// own content, so covering windows and other workspaces never show.
pub(super) fn screenshot_toplevel(identifier: &str) -> anyhow::Result<RgbaFrame> {
    screenshot_toplevel_on(Connection::connect_to_env()?, identifier, None)
}

/// [`screenshot_toplevel`] on `conn`, with every round trip bounded by
/// `deadline` when there is one, so a stalled compositor ends the copy instead
/// of hanging it.
pub(super) fn screenshot_toplevel_on(
    conn: Connection,
    identifier: &str,
    deadline: Option<std::time::Instant>,
) -> anyhow::Result<RgbaFrame> {
    let state = CapState {
        toplevel_capture: true,
        ..CapState::default()
    };
    let mut client = Client::open(conn, state, deadline)?;
    exposed(&client.state.toplevel_list)?;
    let source_mgr = exposed(&client.state.toplevel_source_mgr)?;
    client.roundtrips(3, deadline)?;

    let handle = client
        .state
        .toplevels
        .iter()
        .find_map(|(handle, known)| (known == identifier).then(|| handle.clone()))
        .ok_or_else(|| anyhow::anyhow!("the compositor no longer lists toplevel {identifier:?}"))?;
    let source: ExtImageCaptureSourceV1 = source_mgr.create_source(&handle, &client.qh(), ());
    copy_source(&mut client, source, deadline)?.into_rgba()
}

fn copy_source(
    client: &mut Client<CapState>,
    source: ExtImageCaptureSourceV1,
    deadline: Option<std::time::Instant>,
) -> anyhow::Result<super::shm::RawFrame> {
    let qh = client.qh();
    let copy_mgr = exposed(&client.state.copy_mgr)?;
    let shm = exposed(&client.state.shm)?;

    let session: ExtImageCopyCaptureSessionV1 = copy_mgr.create_session(
        &source,
        ext_image_copy_capture_manager_v1::Options::empty(),
        &qh,
        (),
    );

    // Wait for the session to announce buffer dimensions + format + done.
    let within = |wait: Duration| {
        let until = std::time::Instant::now() + wait;
        deadline.map_or(until, |deadline| deadline.min(until))
    };
    let specs_by = within(Duration::from_secs(3));
    while !client.state.done && !client.state.stopped && std::time::Instant::now() < specs_by {
        client.roundtrip(deadline)?;
        let state = &mut client.state;
        if state.width > 0 && state.height > 0 && state.fmt.is_some() {
            // Some compositors don't emit `done` explicitly — proceed once
            // we have geometry + format.
            state.done = true;
        }
    }
    let state = &client.state;
    if state.stopped {
        anyhow::bail!("ext-image-copy-capture session stopped before reporting buffer specs");
    }
    if !state.done || state.width == 0 || state.height == 0 || state.fmt.is_none() {
        anyhow::bail!(
            "ext-image-copy-capture session never reported buffer specs (w={}, h={}, fmt={:?})",
            state.width,
            state.height,
            state.fmt
        );
    }

    let stride = state
        .width
        .checked_mul(4)
        .ok_or_else(|| anyhow::anyhow!("capture row overflow"))?;
    let buffer = super::shm::Buffer::create(
        &shm,
        &qh,
        (state.fmt.unwrap(), state.width, state.height, stride),
    )?;

    // Create + run the frame.
    let frame: ExtImageCopyCaptureFrameV1 = session.create_frame(&qh, ());
    frame.attach_buffer(&buffer.object);
    frame.capture();
    let frame_by = within(Duration::from_secs(5));
    client.dispatch_until("ext-image-copy-capture frame", frame_by, |s| {
        s.frame != FrameOutcome::Pending || s.stopped
    })?;
    frame.destroy();
    session.destroy();
    source.destroy();
    client.state.frame.finish(client.state.stopped)?;
    buffer.read(false)
}

impl Globals for CapState {
    fn global(&mut self, global: Global<'_, Self>) {
        global.bind_to(&mut self.shm, 1);
        global.bind_to(&mut self.copy_mgr, 1);
        if self.toplevel_capture {
            global.bind_to(&mut self.toplevel_list, 1);
            global.bind_to(&mut self.toplevel_source_mgr, 1);
        } else {
            global.bind_to(&mut self.source_mgr, 1);
            if self.output.is_none() {
                self.output = global.bind(4);
            }
        }
    }
}

client_state!(CapState);
ignore_events!(CapState: WlOutput, WlShm, WlShmPool, WlBuffer, ExtImageCaptureSourceV1,
    ExtOutputImageCaptureSourceManagerV1, ExtForeignToplevelImageCaptureSourceManagerV1,
    ExtImageCopyCaptureManagerV1);

impl Dispatch<ExtForeignToplevelListV1, ()> for CapState {
    fn event(
        _: &mut Self,
        _: &ExtForeignToplevelListV1,
        _: ext_foreign_toplevel_list_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }

    event_created_child!(CapState, ExtForeignToplevelListV1, [
        EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ()),
    ]);
}
impl Dispatch<ExtForeignToplevelHandleV1, ()> for CapState {
    fn event(
        state: &mut Self,
        handle: &ExtForeignToplevelHandleV1,
        event: ext_foreign_toplevel_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_foreign_toplevel_handle_v1::Event::Identifier { identifier } => {
                state.toplevels.push((handle.clone(), identifier));
            }
            ext_foreign_toplevel_handle_v1::Event::Closed => {
                state.toplevels.retain(|(known, _)| known != handle);
                handle.destroy();
            }
            _ => {}
        }
    }
}
impl Dispatch<ExtImageCopyCaptureSessionV1, ()> for CapState {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureSessionV1,
        event: <ExtImageCopyCaptureSessionV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_session_v1::Event as Ev;
        match event {
            Ev::BufferSize { width, height } => {
                state.width = width;
                state.height = height;
            }
            Ev::ShmFormat { format } if state.fmt.is_none() => {
                state.fmt = format
                    .into_result()
                    .ok()
                    .filter(|&f| super::shm::supported(f));
            }
            Ev::Done => {
                state.done = true;
            }
            Ev::Stopped => {
                state.stopped = true;
            }
            _ => {}
        }
    }
}
impl Dispatch<ExtImageCopyCaptureFrameV1, ()> for CapState {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureFrameV1,
        event: <ExtImageCopyCaptureFrameV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.frame.record(event);
    }
}

#[cfg(test)]
mod tests {
    use super::FrameOutcome;
    use ext_image_copy_capture_frame_v1::{Event as Ev, FailureReason};
    use wayland_client::WEnum;
    use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_frame_v1;

    fn failed(reason: WEnum<FailureReason>) -> Ev {
        Ev::Failed { reason }
    }

    fn outcome(events: Vec<Ev>) -> FrameOutcome {
        let mut frame = FrameOutcome::default();
        for event in events {
            frame.record(event);
        }
        frame
    }

    fn finish(events: Vec<Ev>, stopped: bool) -> Result<(), String> {
        outcome(events).finish(stopped).map_err(|e| e.to_string())
    }

    #[test]
    fn frame_outcome_matches_the_previous_flag_priority() {
        let stopped_early = "ext-image-copy-capture session stopped before the frame was ready";
        let timed_out = "ext-image-copy-capture frame timed out without ready event";
        let reason_2 = "ext-image-copy-capture frame failed (reason=Some(2))";
        assert_eq!(finish(vec![], false), Err(timed_out.into()));
        assert_eq!(finish(vec![], true), Err(stopped_early.into()));
        assert_eq!(finish(vec![Ev::Ready], false), Ok(()));
        assert_eq!(finish(vec![Ev::Ready], true), Ok(()));
        assert_eq!(
            finish(vec![failed(WEnum::Value(FailureReason::Stopped))], false),
            Err(reason_2.into())
        );
        assert_eq!(
            finish(vec![failed(WEnum::Unknown(99))], true),
            Err("ext-image-copy-capture frame failed (reason=None)".into())
        );
        assert_eq!(
            finish(
                vec![Ev::Ready, failed(WEnum::Value(FailureReason::Stopped))],
                true
            ),
            Err(reason_2.into())
        );
        assert_eq!(
            finish(
                vec![failed(WEnum::Value(FailureReason::Stopped)), Ev::Ready],
                false
            ),
            Err(reason_2.into())
        );
        assert_eq!(
            outcome(vec![
                failed(WEnum::Value(FailureReason::Unknown)),
                failed(WEnum::Value(FailureReason::BufferConstraints)),
            ]),
            FrameOutcome::Failed(Some(1))
        );
        assert_eq!(
            outcome(vec![
                failed(WEnum::Value(FailureReason::Stopped)),
                failed(WEnum::Unknown(7))
            ]),
            FrameOutcome::Failed(None)
        );
    }
}
