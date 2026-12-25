// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Output capture via `ext-image-copy-capture-v1` (staging protocol).
//!
//! The wlroots `zwlr_screencopy_manager_v1` capture path in `mod.rs` works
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

use wayland_client::{
    event_created_child,
    protocol::{
        wl_buffer::WlBuffer,
        wl_callback::WlCallback,
        wl_output::WlOutput,
        wl_registry,
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
    },
    Connection, Dispatch, EventQueue, Proxy, QueueHandle,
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
    let conn = Connection::connect_to_env()?;
    let mut queue = conn.new_event_queue::<CapState>();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());

    let mut state = CapState::default();
    queue.roundtrip(&mut state)?;
    for _ in 0..3 {
        queue.roundtrip(&mut state)?;
    }

    let output = state
        .output
        .clone()
        .ok_or_else(|| anyhow::anyhow!("compositor exposed no wl_output"))?;
    let source_mgr = state.source_mgr.clone().ok_or_else(|| {
        anyhow::anyhow!("compositor does not expose ext_output_image_capture_source_manager_v1")
    })?;
    let source: ExtImageCaptureSourceV1 = source_mgr.create_source(&output, &qh, ());
    copy_source(&conn, &mut queue, &mut state, source, None)?.into_rgba()
}

/// Capture the toplevel whose `ext_foreign_toplevel_handle_v1` carries
/// `identifier` and return its RGBA pixels. The compositor copies that window's
/// own content, so covering windows and other workspaces never show.
pub(super) fn screenshot_toplevel(identifier: &str) -> anyhow::Result<RgbaFrame> {
    toplevel_copy(Connection::connect_to_env()?, identifier, None)
}

/// [`screenshot_toplevel`] on the attested niri socket, with every round
/// trip bounded by `deadline`, so a stalled niri ends the copy instead of
/// hanging it.
pub(super) fn screenshot_niri_toplevel(
    identifier: &str,
    deadline: std::time::Instant,
) -> anyhow::Result<RgbaFrame> {
    let conn = Connection::from_socket(super::niri::attested_wayland_socket()?)?;
    toplevel_copy(conn, identifier, Some(deadline))
}

fn toplevel_copy(
    conn: Connection,
    identifier: &str,
    deadline: Option<std::time::Instant>,
) -> anyhow::Result<RgbaFrame> {
    let mut queue = conn.new_event_queue::<CapState>();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());

    let mut state = CapState {
        toplevel_capture: true,
        ..CapState::default()
    };
    super::connection::sync_by(&conn, &mut queue, &mut state, deadline)?;
    if state.toplevel_list.is_none() {
        anyhow::bail!("compositor does not expose ext_foreign_toplevel_list_v1");
    }
    let source_mgr = state.toplevel_source_mgr.clone().ok_or_else(|| {
        anyhow::anyhow!(
            "compositor does not expose ext_foreign_toplevel_image_capture_source_manager_v1"
        )
    })?;
    for _ in 0..3 {
        super::connection::sync_by(&conn, &mut queue, &mut state, deadline)?;
    }

    let handle = state
        .toplevels
        .iter()
        .find_map(|(handle, known)| (known == identifier).then(|| handle.clone()))
        .ok_or_else(|| anyhow::anyhow!("the compositor no longer lists toplevel {identifier:?}"))?;
    let source: ExtImageCaptureSourceV1 = source_mgr.create_source(&handle, &qh, ());
    copy_source(&conn, &mut queue, &mut state, source, deadline)?.into_rgba()
}

/// One round trip, bounded by `deadline` when there is one.
fn copy_source(
    conn: &Connection,
    queue: &mut EventQueue<CapState>,
    state: &mut CapState,
    source: ExtImageCaptureSourceV1,
    deadline: Option<std::time::Instant>,
) -> anyhow::Result<super::shm::RawFrame> {
    let qh = queue.handle();
    let copy_mgr = state.copy_mgr.clone().ok_or_else(|| {
        anyhow::anyhow!("compositor does not expose ext_image_copy_capture_manager_v1")
    })?;
    let shm = state
        .shm
        .clone()
        .ok_or_else(|| anyhow::anyhow!("compositor does not expose wl_shm"))?;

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
    while !state.done && !state.stopped && std::time::Instant::now() < specs_by {
        super::connection::sync_by(conn, queue, state, deadline)?;
        if state.width > 0 && state.height > 0 && state.fmt.is_some() {
            // Some compositors don't emit `done` explicitly — proceed once
            // we have geometry + format.
            state.done = true;
        }
    }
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
    super::connection::dispatch_until(
        queue,
        state,
        frame_by,
        "ext-image-copy-capture frame",
        |s| s.frame != FrameOutcome::Pending || s.stopped,
    )?;
    frame.destroy();
    session.destroy();
    source.destroy();
    state.frame.finish(state.stopped)?;
    buffer.read(false)
}

wayland_client::delegate_dispatch!(CapState: [WlCallback: super::connection::Answered] => super::connection::Answered);

impl Dispatch<wl_registry::WlRegistry, ()> for CapState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_output" if !state.toplevel_capture => {
                    if state.output.is_none() {
                        state.output =
                            Some(registry.bind::<WlOutput, _, _>(name, version.min(4), qh, ()));
                    }
                }
                "wl_shm" => {
                    state.shm = Some(registry.bind::<WlShm, _, _>(name, 1, qh, ()));
                }
                "ext_foreign_toplevel_list_v1" if state.toplevel_capture => {
                    state.toplevel_list =
                        Some(registry.bind::<ExtForeignToplevelListV1, _, _>(name, 1, qh, ()));
                }
                "ext_foreign_toplevel_image_capture_source_manager_v1"
                    if state.toplevel_capture =>
                {
                    state.toplevel_source_mgr = Some(
                        registry.bind::<ExtForeignToplevelImageCaptureSourceManagerV1, _, _>(
                            name,
                            1,
                            qh,
                            (),
                        ),
                    );
                }
                "ext_output_image_capture_source_manager_v1" if !state.toplevel_capture => {
                    state.source_mgr =
                        Some(registry.bind::<ExtOutputImageCaptureSourceManagerV1, _, _>(
                            name,
                            1,
                            qh,
                            (),
                        ));
                }
                "ext_image_copy_capture_manager_v1" => {
                    state.copy_mgr =
                        Some(registry.bind::<ExtImageCopyCaptureManagerV1, _, _>(name, 1, qh, ()));
                }
                _ => {}
            }
        }
    }
}

wayland_client::delegate_noop!(CapState: ignore WlOutput);
wayland_client::delegate_noop!(CapState: ignore WlShm);
wayland_client::delegate_noop!(CapState: ignore WlShmPool);
wayland_client::delegate_noop!(CapState: ignore WlBuffer);
wayland_client::delegate_noop!(CapState: ignore ExtOutputImageCaptureSourceManagerV1);
wayland_client::delegate_noop!(CapState: ignore ExtForeignToplevelImageCaptureSourceManagerV1);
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
wayland_client::delegate_noop!(CapState: ignore ExtImageCaptureSourceV1);
wayland_client::delegate_noop!(CapState: ignore ExtImageCopyCaptureManagerV1);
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
