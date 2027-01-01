// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The desktop layout in logical pixels on KWin and GNOME Mutter.
//!
//! Portal/libei pointer input takes logical desktop coordinates on both, while
//! their screenshots can be physical pixels. On a scaled output those two
//! frames differ, so a coordinate read off the screenshot lands in the wrong
//! place. This reads the layout into the [`DesktopFrame`] Hyprland and niri
//! publish, so capture and input share one frame, whatever the layout's origin.

use anyhow::Context as _;
use std::time::{Duration, Instant};
use wayland_client::{protocol::wl_output, Connection, Dispatch, Proxy as _, QueueHandle};
use wayland_protocols::xdg::xdg_output::zv1::client::{
    zxdg_output_manager_v1::ZxdgOutputManagerV1,
    zxdg_output_v1::{self, ZxdgOutputV1},
};

use super::compositor_peer::wayland_connection_with_timeout;
use super::connection::{client_state, Client, Global, Globals};
use super::frame::{DesktopFrame, FrameOutput};
use crate::routes::Backend;
use crate::wayland_display::IpcCompositor;
use cua_driver_core::desktop_state::foreground::operation_deadline;
use cua_driver_core::os::Monitor;

/// One output's logical rectangle plus its current mode, as announced.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct OutputRect {
    pub(super) name: String,
    pub(super) x: i32,
    pub(super) y: i32,
    pub(super) width: i32,
    pub(super) height: i32,
    mode_width: i32,
    mode_height: i32,
    pub(super) transform: u32,
}

impl OutputRect {
    fn logical_size(&self) -> Option<(u32, u32)> {
        (self.width > 0 && self.height > 0).then_some((self.width as u32, self.height as u32))
    }

    pub(super) fn oriented_mode(&self) -> (u32, u32) {
        let mode = (
            self.mode_width.max(0) as u32,
            self.mode_height.max(0) as u32,
        );
        super::geometry::logical_output_size(mode, self.transform)
    }
}

/// A compositor whose layout this module reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Compositor {
    KWin,
    Mutter,
    Wlroots,
}

impl Compositor {
    fn backend(self) -> Backend {
        match self {
            Self::KWin => Backend::KWin,
            Self::Mutter => Backend::Gnome,
            Self::Wlroots => Backend::Wlr,
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Compositor::KWin => "KWin",
            Compositor::Mutter => "GNOME Mutter",
            Compositor::Wlroots => "wlroots",
        }
    }
}

/// The globals that tell the compositors apart.
#[derive(Debug, Default)]
struct Announced {
    kwin: bool,
    gtk_shell: bool,
    wlroots: bool,
    screencopy: bool,
}

impl Announced {
    fn note(&mut self, interface: &str) {
        self.kwin |= announces_kwin(interface);
        self.gtk_shell |= interface == "gtk_shell1";
        self.wlroots |= interface.starts_with("zwlr_");
        self.screencopy |= interface == "zwlr_screencopy_manager_v1";
    }

    /// `gtk_shell1` is Mutter's, but phoc (Phosh) announces it too, next to
    /// the wlroots protocols Mutter never does.
    fn compositor(&self) -> Option<Compositor> {
        if self.kwin {
            Some(Compositor::KWin)
        } else if self.gtk_shell && !self.wlroots {
            Some(Compositor::Mutter)
        } else {
            None
        }
    }
}

/// An output a client bound, with its layout as announced so far.
#[derive(Debug)]
pub(super) struct Output {
    /// The registry name, also the user data of both objects.
    pub(super) id: u32,
    pub(super) object: wl_output::WlOutput,
    logical: Option<ZxdgOutputV1>,
    pub(super) rect: OutputRect,
    pending: OutputRect,
}

/// Every output of one client, whose state delegates their events here.
#[derive(Debug, Default)]
pub(super) struct Outputs {
    staged: bool,
    manager: Option<ZxdgOutputManagerV1>,
    pub(super) all: Vec<Output>,
}

impl Outputs {
    pub(super) fn global<S>(&mut self, global: &Global<'_, S>)
    where
        S: Dispatch<ZxdgOutputManagerV1, ()> + Dispatch<wl_output::WlOutput, u32> + 'static,
    {
        global.bind_to(&mut self.manager, 3);
        if let Some(object) = global.bind_with(4, global.name) {
            self.all.push(Output {
                id: global.name,
                object,
                logical: None,
                rect: OutputRect::default(),
                pending: OutputRect::default(),
            });
        }
    }

    pub(super) fn removed(&mut self, id: u32) {
        self.all.retain(|output| {
            if output.id == id {
                output.logical.iter().for_each(ZxdgOutputV1::destroy);
                if output.object.version() >= 3 {
                    output.object.release();
                }
            }
            output.id != id
        });
    }

    /// Ask for the logical layout of every output not asked for yet. The next
    /// round trip brings it. `None` when the compositor does not report one.
    pub(super) fn ask_logical<S>(&mut self, qh: &QueueHandle<S>) -> Option<()>
    where
        S: Dispatch<ZxdgOutputV1, u32> + 'static,
    {
        let manager = self.manager.as_ref()?;
        for output in &mut self.all {
            output
                .logical
                .get_or_insert_with(|| manager.get_xdg_output(&output.object, qh, output.id));
        }
        Some(())
    }

    fn rect(&mut self, id: u32, done: Option<bool>) -> Option<&mut OutputRect> {
        let output = self.all.iter_mut().find(|output| output.id == id)?;
        if self.staged {
            let legacy = output.logical.as_ref().is_some_and(|l| l.version() < 3);
            // Physical fields wait too since desktop_frame callers only use (x, y).
            if done == Some(legacy) {
                output.rect = output.pending.clone();
            }
            return Some(&mut output.pending);
        }
        Some(&mut output.rect)
    }
}

impl<S> Dispatch<wl_output::WlOutput, u32, S> for Outputs
where
    S: Dispatch<wl_output::WlOutput, u32> + AsMut<Outputs>,
{
    fn event(
        state: &mut S,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        id: &u32,
        _: &Connection,
        _: &QueueHandle<S>,
    ) {
        let done = matches!(event, wl_output::Event::Done).then_some(false);
        let Some(rect) = state.as_mut().rect(*id, done) else {
            return;
        };
        match event {
            wl_output::Event::Mode {
                flags,
                width,
                height,
                ..
            } => {
                if super::connection::is_current_output_mode(flags) && width > 0 && height > 0 {
                    rect.mode_width = width;
                    rect.mode_height = height;
                }
            }
            wl_output::Event::Name { name } => rect.name = name,
            wl_output::Event::Geometry {
                transform: wayland_client::WEnum::Value(transform),
                ..
            } => {
                rect.transform = transform as u32;
            }
            _ => {}
        }
    }
}

impl<S> Dispatch<ZxdgOutputV1, u32, S> for Outputs
where
    S: Dispatch<ZxdgOutputV1, u32> + AsMut<Outputs>,
{
    fn event(
        state: &mut S,
        _: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        id: &u32,
        _: &Connection,
        _: &QueueHandle<S>,
    ) {
        let done = matches!(event, zxdg_output_v1::Event::Done).then_some(true);
        let Some(rect) = state.as_mut().rect(*id, done) else {
            return;
        };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                rect.x = x;
                rect.y = y;
            }
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                rect.width = width;
                rect.height = height;
            }
            zxdg_output_v1::Event::Name { name } => rect.name = name,
            _ => {}
        }
    }
}

/// Make a client's state track its [`Outputs`], which it holds in `$outputs`.
macro_rules! track_outputs {
    ($state:ty, $outputs:ident) => {
        impl AsMut<$crate::wayland::logical_layout::Outputs> for $state {
            fn as_mut(&mut self) -> &mut $crate::wayland::logical_layout::Outputs {
                &mut self.$outputs
            }
        }
        wayland_client::delegate_dispatch!($state: [
            wayland_client::protocol::wl_output::WlOutput: u32
        ] => $crate::wayland::logical_layout::Outputs);
        wayland_client::delegate_dispatch!($state: [
            wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_v1::ZxdgOutputV1: u32
        ] => $crate::wayland::logical_layout::Outputs);
        $crate::wayland::connection::ignore_events!($state:
            wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_manager_v1::ZxdgOutputManagerV1);
    };
}
pub(super) use track_outputs;

/// What the compositor reported: which globals it announced, and its outputs.
#[derive(Debug, Default)]
struct Report {
    announced: Announced,
    known: Option<Compositor>,
    outputs: Outputs,
}

impl Globals for Report {
    fn global(&mut self, global: Global<'_, Self>) {
        self.announced.note(global.interface);
        self.outputs.global(&global);
    }

    fn removed(&mut self, name: u32) {
        self.outputs.removed(name);
    }
}

client_state!(Report);
track_outputs!(Report, outputs);

/// Legacy window clicks aim at the first output, even when the desktop spans
/// several outputs. Use its logical position and size together. Without
/// xdg-output the only available extent is the oriented current mode at (0, 0).
#[cfg(feature = "portal-input")]
pub(super) fn first_output_centre(connection: Connection) -> anyhow::Result<(i32, i32)> {
    let mut client = Client::open(connection, Report::default(), None)?;
    let qh = client.qh();
    let logical = client.state.outputs.ask_logical(&qh).is_some();
    client.roundtrip(None)?;
    let Some(output) = client.state.outputs.all.first() else {
        return Ok((0, 0));
    };
    let rect = &output.rect;
    let (width, height) = if logical {
        rect.logical_size()
            .context("first output has no logical size")?
    } else {
        rect.oriented_mode()
    };
    Ok((
        rect.x
            .checked_add_unsigned(width / 2)
            .context("output centre x overflow")?,
        rect.y
            .checked_add_unsigned(height / 2)
            .context("output centre y overflow")?,
    ))
}

/// Whether a global is one of KWin's output globals. Matched by prefix because
/// the names change between releases: 6.8 replaced `kde_output_device_v2` with
/// `kde_output_device_registry_v2`, and an exact match then looks like another
/// compositor and silently loses the logical frame.
fn announces_kwin(interface: &str) -> bool {
    interface.starts_with("kde_output_")
}

/// The desktop frame of these outputs: their logical bounding box, with frame
/// pixel (0, 0) at its top-left layout point, and the largest output scale,
/// which is the scale a whole-desktop capture is rendered at.
fn frame_of(compositor: Compositor, outputs: &[OutputRect]) -> anyhow::Result<DesktopFrame> {
    anyhow::ensure!(
        !outputs.is_empty(),
        "{} announced no output layout",
        compositor.name()
    );
    let frame_outputs = outputs
        .iter()
        .map(|output| match output.logical_size() {
            Some((width, height)) => Ok(FrameOutput {
                name: output.name.clone(),
                scale: output_scale(output),
                x: output.x,
                y: output.y,
                width,
                height,
            }),
            None => anyhow::bail!(
                "{} output {:?} has no logical size: {}x{}",
                compositor.name(),
                output.name,
                output.width,
                output.height
            ),
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    compositor.backend().desktop_frame(frame_outputs)
}

/// Physical pixels per logical pixel. Compared by area, so a rotated output
/// (whose mode is reported before the rotation) cannot skew the result.
pub(super) fn output_scale(output: &OutputRect) -> f64 {
    let logical = f64::from(output.width) * f64::from(output.height);
    let physical = f64::from(output.mode_width) * f64::from(output.mode_height);
    if logical <= 0.0 || physical <= 0.0 {
        return 1.0;
    }
    ((physical / logical).sqrt() * 100.0).round() / 100.0
}

/// The first KWin release known to capture a quarter-turned output correctly.
/// Measured: 6.3.6 distorts it, even alone at scale 1; 6.6.6 and 6.8.2 do not.
/// 6.4 and 6.5 were not measured, so they count as distorting: a refused click
/// is better than one that silently misses.
const FIRST_UNDISTORTED_RELEASE: (u32, u32) = (6, 6);

/// Outputs whose part of a whole-desktop capture does not match the screen.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DistortedCapture {
    pub outputs: Vec<String>,
    pub kwin_version: String,
}

impl DistortedCapture {
    /// Refuse a layout point on one of these outputs: a pixel read off the
    /// screenshot there is not that point on the screen.
    pub(crate) fn admit(
        &self,
        frame: &DesktopFrame,
        frame_point: (i32, i32),
        layout_point: (i32, i32),
    ) -> anyhow::Result<()> {
        let (x, y) = layout_point;
        let on_output = |output: &&FrameOutput| {
            let (x, y) = (i64::from(x), i64::from(y));
            x >= i64::from(output.x)
                && y >= i64::from(output.y)
                && x < i64::from(output.x) + i64::from(output.width)
                && y < i64::from(output.y) + i64::from(output.height)
        };
        match frame
            .outputs
            .iter()
            .filter(|output| self.outputs.contains(&output.name))
            .find(on_output)
        {
            Some(output) => anyhow::bail!(
                "desktop point ({}, {}) is on {}, a rotated output that KWin {} captures \
                 distorted, so the screenshot does not match the screen there; KWin {}.{} \
                 and later capture it correctly",
                frame_point.0,
                frame_point.1,
                output.name,
                self.kwin_version,
                FIRST_UNDISTORTED_RELEASE.0,
                FIRST_UNDISTORTED_RELEASE.1,
            ),
            None => Ok(()),
        }
    }
}

/// The desktop frame and what its capture gets wrong (KWin only).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DesktopLayout {
    pub backend: Backend,
    pub composite: bool,
    pub frame: DesktopFrame,
    pub distorted: Option<DistortedCapture>,
}

/// `major.minor` and the full version from KWin's support report.
pub(crate) fn reported_version(support: &str) -> Option<((u32, u32), String)> {
    let (_, rest) = support.split_once("KWin version: ")?;
    let end = rest
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(rest.len());
    let version = &rest[..end];
    let mut parts = version.split('.').map(str::parse::<u32>);
    let release = (parts.next()?.ok()?, parts.next()?.ok()?);
    Some((release, version.to_owned()))
}

fn distorted_capture(
    outputs: &[OutputRect],
    support: impl FnOnce() -> Option<String>,
) -> Option<DistortedCapture> {
    let turned: Vec<String> = outputs
        .iter()
        .filter(|output| output.transform % 2 == 1)
        .map(|output| output.name.clone())
        .collect();
    if turned.is_empty() {
        return None;
    }
    let reported = support().as_deref().and_then(reported_version);
    match reported {
        Some((release, _)) if release >= FIRST_UNDISTORTED_RELEASE => None,
        Some((_, kwin_version)) => Some(DistortedCapture {
            outputs: turned,
            kwin_version,
        }),
        None => Some(DistortedCapture {
            outputs: turned,
            kwin_version: "of an unknown version".to_owned(),
        }),
    }
}

/// KWin and Mutter expose a whole-desktop image. Generic wlroots exposes
/// only individual outputs, and keeps its first-output default when no
/// output was requested.
pub(crate) fn desktop_layout(named: bool) -> anyhow::Result<Option<DesktopLayout>> {
    let Some((compositor, outputs)) = query(named)? else {
        return Ok(None);
    };
    let distorted = match compositor {
        Compositor::KWin => distorted_capture(&outputs, super::kwin_helper::support_information),
        Compositor::Mutter | Compositor::Wlroots => None,
    };
    Ok(Some(DesktopLayout {
        backend: compositor.backend(),
        composite: compositor == Compositor::Wlroots,
        frame: frame_of(compositor, &outputs)?,
        distorted,
    }))
}

// Cache successful probes, including Some(None) for an unsupported compositor.
static CACHE: std::sync::Mutex<Option<Option<Client<Report>>>> = std::sync::Mutex::new(None);

pub(crate) fn desktop_frame() -> anyhow::Result<Option<DesktopFrame>> {
    if super::is_inject_mode() || IpcCompositor::Sway.known() == Some(true) {
        return Ok(None);
    }
    let end = operation_deadline(Duration::from_secs(1));
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if matches!(*cache, Some(None)) {
        return Ok(None);
    }
    let mut client = match cache.take().flatten().take_if(|c| c.drain(end)) {
        Some(client) => client,
        None => {
            let mut report = Report::default();
            report.outputs.staged = true;
            let conn = wayland_connection_with_timeout(end - Instant::now()).context(UNASKED)?;
            Client::open(conn, report, Some(end)).context(UNASKED)?
        }
    };
    let layout = query_on(&mut client, false, Some(end))?;
    *cache = Some(layout.as_ref().map(|_| client));
    layout.map(|(kind, all)| frame_of(kind, &all)).transpose()
}

/// The largest output scale of a KWin or Mutter desktop, which KWin also runs
/// XWayland at.
pub(crate) fn largest_scale() -> anyhow::Result<Option<f64>> {
    let Some((compositor, outputs)) = query(false)? else {
        return Ok(None);
    };
    Ok(Some(frame_of(compositor, &outputs)?.scale))
}

/// The frame plus the monitor list `get_desktop_state` reports, both from one
/// read of the layout, in the shape the Hyprland and niri adapters publish.
pub(crate) fn screen_report() -> anyhow::Result<Option<(DesktopFrame, Vec<Monitor>)>> {
    let Some((compositor, outputs)) = query(true)? else {
        return Ok(None);
    };
    let mut frame = frame_of(compositor, &outputs)?;
    if compositor == Compositor::Wlroots {
        // The legacy generic screencopy is the first wl_output in raw
        // buffer pixels. Named outputs use their logical layout rectangles.
        let first = &outputs[0];
        frame.x = 0;
        frame.y = 0;
        frame.width = first.mode_width.try_into()?;
        frame.height = first.mode_height.try_into()?;
        frame.scale = 1.;
    }
    Ok(Some(frame.screen_report()))
}

const UNASKED: &str =
    "the Wayland compositor could not be asked whether it is KWin or GNOME Mutter";

fn query(named: bool) -> anyhow::Result<Option<(Compositor, Vec<OutputRect>)>> {
    let connection = Connection::connect_to_env().context(UNASKED)?;
    let mut client = Client::open(connection, Report::default(), None).context(UNASKED)?;
    query_on(&mut client, named, None)
}

fn query_on(
    client: &mut Client<Report>,
    named: bool,
    deadline: Option<Instant>,
) -> anyhow::Result<Option<(Compositor, Vec<OutputRect>)>> {
    let qh = client.qh();
    let report = &mut client.state;
    let compositor = report.announced.compositor().or_else(|| {
        (named && report.announced.screencopy && report.outputs.manager.is_some())
            .then_some(Compositor::Wlroots)
    });
    let Some(compositor) = report.known.or(compositor) else {
        return Ok(None);
    };
    let name = compositor.name();
    let ready = |o: &Output| o.rect.logical_size().is_some();
    if report.known.replace(compositor).is_none() || !report.outputs.all.iter().all(ready) {
        let missing = || format!("{name} did not announce zxdg_output_manager_v1");
        report.outputs.ask_logical(&qh).with_context(missing)?;
        let context = || format!("{name}'s output layout could not be read");
        client.roundtrip(deadline).with_context(context)?;
        // Only the initial layout can use a round trip in place of a missing done.
        for output in &mut client.state.outputs.all {
            if output.rect.logical_size().is_none() && output.pending.logical_size().is_some() {
                output.rect = output.pending.clone();
            }
        }
    }
    let mut outputs: Vec<_> = client
        .state
        .outputs
        .all
        .iter()
        .map(|o| o.rect.clone())
        .collect();
    if compositor == Compositor::Wlroots {
        // Keep powered connectors available when another one has no current mode.
        outputs.retain(|o| o.mode_width > 0 && o.mode_height > 0);
        if outputs.is_empty()
            || outputs
                .iter()
                .any(|o| o.name.is_empty() || o.logical_size().is_none())
        {
            // Older compositors need not publish the names required to bind
            // screencopy to an exact output. Keep their previous fallback.
            return Ok(None);
        }
    }
    Ok(Some((compositor, outputs)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env;
    use std::io::{Read as _, Write as _};
    use std::os::unix::net::{UnixListener, UnixStream};
    use wayland_client::backend::Backend;

    fn output(x: i32, y: i32, width: i32, height: i32, mode: (i32, i32)) -> OutputRect {
        OutputRect {
            name: String::new(),
            x,
            y,
            width,
            height,
            mode_width: mode.0,
            mode_height: mode.1,
            transform: 0,
        }
    }

    // A portrait 1080p at 1.25 beside a landscape 1440p at 1.25.
    fn two_monitors() -> [OutputRect; 2] {
        [
            output(0, 0, 864, 1536, (1080, 1920)),
            output(864, 0, 2048, 1152, (2560, 1440)),
        ]
    }

    #[test]
    fn frame_is_the_bounding_box_of_every_output_in_logical_pixels() {
        let frame = frame_of(Compositor::KWin, &two_monitors()).unwrap();
        assert_eq!(
            (frame.x, frame.y, frame.width, frame.height),
            (0, 0, 2912, 1536)
        );
    }

    #[test]
    fn a_layout_away_from_the_origin_maps_frame_pixels_onto_its_outputs() {
        // Only the output at (864, 0) is left on.
        let frame = frame_of(
            Compositor::KWin,
            &[output(864, 0, 1920, 1080, (1920, 1080))],
        )
        .unwrap();
        assert_eq!(
            (frame.x, frame.y, frame.width, frame.height),
            (864, 0, 1920, 1080)
        );
        assert_eq!(frame.to_layout(0, 0), (864, 0));
        assert_eq!(frame.to_layout(1919, 1079), (2783, 1079));

        // An output above and left of the layout origin.
        let frame = frame_of(
            Compositor::KWin,
            &[
                output(-1920, -200, 1920, 1080, (1920, 1080)),
                output(0, 0, 1920, 1080, (1920, 1080)),
            ],
        )
        .unwrap();
        assert_eq!(
            (frame.x, frame.y, frame.width, frame.height),
            (-1920, -200, 3840, 1280)
        );
        assert_eq!(frame.to_layout(1920, 200), (0, 0));
        assert!(frame.output_contains_layout(-1920, -200));
        assert!(!frame.output_contains_layout(-1, 900));
    }

    #[test]
    fn window_records_land_on_the_pixels_of_a_logical_workspace_capture() {
        // KWin's CaptureWorkspace without native resolution is the union of the
        // outputs' logical rectangles at one pixel per logical pixel, with pixel
        // (0, 0) at its top-left layout point. Here: a 1x output above and left
        // of the origin, a 2x output at it, and a 1.25x one off to the right.
        let frame = frame_of(
            Compositor::KWin,
            &[
                output(-1920, -200, 1920, 1080, (1920, 1080)),
                output(0, 0, 1280, 720, (2560, 1440)),
                output(1280, 100, 2048, 1152, (2560, 1440)),
            ],
        )
        .unwrap();
        assert_eq!((frame.width, frame.height), (5248, 1452));
        let window = |x, y| crate::x11::WindowInfo {
            xid: 0,
            pid: None,
            app_name: String::new(),
            title: String::new(),
            is_on_screen: true,
            z_index: None,
            x,
            y,
            width: 100,
            height: 100,
        };
        let mut windows = [window(-1920, -200), window(0, 0), window(1290, 110)];
        crate::os::screen::rebase_windows(&mut windows, (frame.x, frame.y));
        let corners: Vec<_> = windows.iter().map(|w| (w.x, w.y)).collect();
        assert_eq!(corners, [(0, 0), (1920, 200), (3210, 310)]);
    }

    #[test]
    fn scale_is_the_largest_output_scale_in_any_announcement_order() {
        let low = output(0, 0, 1920, 1080, (1920, 1080));
        let high = output(1920, 0, 960, 540, (1920, 1080));
        assert_eq!(
            frame_of(Compositor::KWin, &[low.clone(), high.clone()])
                .unwrap()
                .scale,
            2.0
        );
        assert_eq!(frame_of(Compositor::KWin, &[high, low]).unwrap().scale, 2.0);
    }

    #[test]
    fn every_kwin_release_tested_is_recognised_by_its_output_globals() {
        // Announced by KWin 6.3.6 and by 6.8.2, which replaced the first name.
        assert!(announces_kwin("kde_output_device_v2"));
        assert!(announces_kwin("kde_output_device_registry_v2"));
    }

    #[test]
    fn globals_other_compositors_also_announce_are_not_taken_for_kwin() {
        for interface in [
            "wl_output",
            "zxdg_output_manager_v1",
            "org_kde_kwin_idle",
            "org_kde_kwin_server_decoration_manager",
            "zwlr_output_manager_v1",
        ] {
            assert!(!announces_kwin(interface), "{interface}");
        }
    }

    #[test]
    fn no_outputs_is_an_error() {
        assert_eq!(
            frame_of(Compositor::KWin, &[]).unwrap_err().to_string(),
            "KWin announced no output layout"
        );
        assert_eq!(
            frame_of(Compositor::Mutter, &[]).unwrap_err().to_string(),
            "GNOME Mutter announced no output layout"
        );
    }

    #[test]
    fn an_output_with_no_logical_size_is_an_error() {
        let mut unsized_output = output(0, 0, 0, 0, (1920, 1080));
        unsized_output.name = "DP-1".into();
        assert_eq!(
            frame_of(Compositor::KWin, &[unsized_output])
                .unwrap_err()
                .to_string(),
            "KWin output \"DP-1\" has no logical size: 0x0"
        );
    }

    #[test]
    fn scale_comes_from_area_so_rotation_cannot_skew_it() {
        assert_eq!(output_scale(&output(0, 0, 864, 1536, (1920, 1080))), 1.25);
        assert_eq!(output_scale(&output(0, 0, 2048, 1152, (2560, 1440))), 1.25);
        assert_eq!(output_scale(&output(0, 0, 0, 0, (0, 0))), 1.0);
    }

    fn turned_output(name: &str, x: i32) -> OutputRect {
        OutputRect {
            name: name.into(),
            transform: 1,
            ..output(x, 0, 1080, 1920, (1920, 1080))
        }
    }

    // gdbus prints the report as a tuple with escaped newlines.
    fn support(version: &str) -> Option<String> {
        Some(format!(
            "('KWin Support Information:\\n\\nVersion\\n=======\\nKWin version: {version}\\nQt Version: 6.8.2\\n',)"
        ))
    }

    #[test]
    fn a_quarter_turned_output_is_distorted_below_the_first_good_release() {
        let outputs = [
            turned_output("DP-1", 0),
            output(1080, 0, 1920, 1080, (1920, 1080)),
        ];
        assert_eq!(
            distorted_capture(&outputs, || support("6.3.6")),
            Some(DistortedCapture {
                outputs: vec!["DP-1".into()],
                kwin_version: "6.3.6".into(),
            })
        );
        assert_eq!(distorted_capture(&outputs, || support("6.6.0")), None);
        assert_eq!(distorted_capture(&outputs, || support("6.8.2")), None);
        assert_eq!(distorted_capture(&outputs, || support("7.0")), None);
    }

    #[test]
    fn an_unknown_version_with_a_quarter_turned_output_counts_as_distorted() {
        let distorted = distorted_capture(&[turned_output("DP-1", 0)], || None).unwrap();
        assert_eq!(distorted.kwin_version, "of an unknown version");
    }

    #[test]
    fn no_quarter_turned_output_never_needs_the_version() {
        let outputs = [output(0, 0, 1920, 1080, (1920, 1080))];
        let distorted = distorted_capture(&outputs, || unreachable!("no version needed"));
        assert_eq!(distorted, None);
    }

    #[test]
    fn only_a_point_on_a_distorted_output_is_refused() {
        let outputs = [
            turned_output("DP-1", 0),
            output(1080, 0, 1920, 1080, (1920, 1080)),
        ];
        let frame = frame_of(Compositor::KWin, &outputs).unwrap();
        let distorted = distorted_capture(&outputs, || support("6.3.6")).unwrap();
        assert_eq!(
            distorted
                .admit(&frame, (5, 6), (5, 6))
                .unwrap_err()
                .to_string(),
            "desktop point (5, 6) is on DP-1, a rotated output that KWin 6.3.6 captures \
             distorted, so the screenshot does not match the screen there; KWin 6.6 and later \
             capture it correctly"
        );
        assert!(distorted.admit(&frame, (1080, 0), (1080, 0)).is_ok());
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Request {
        Registry(u32),
        Logical { wl: u32, xdg: u32 },
        Sync,
    }

    /// What a scripted compositor does on the wire.
    #[derive(Clone, Default)]
    struct Script {
        globals: Vec<&'static str>,
        xdg_version: Option<u32>,
        /// wl_output v4 connector names and current physical modes.
        modes: Vec<(&'static str, i32, i32)>,
        /// Logical position and size sent for each `get_xdg_output`, in order.
        logical: Vec<(i32, i32, i32, i32)>,
        /// Hang up instead of answering this sync: 1 before the client has
        /// the globals, 2 once it has them.
        hang_up_at_sync: Option<u32>,
        stall_at_sync: Option<u32>,
        requests: Option<std::sync::mpsc::Sender<Request>>,
    }

    fn message(object: u32, opcode: u16, args: &[u8]) -> Vec<u8> {
        let size = 8 + args.len() as u32;
        let mut out = object.to_ne_bytes().to_vec();
        out.extend(((size << 16) | u32::from(opcode)).to_ne_bytes());
        out.extend(args);
        out
    }

    fn global_args(name: u32, interface: &str, version: u32) -> Vec<u8> {
        let mut out = name.to_ne_bytes().to_vec();
        out.extend((interface.len() as u32 + 1).to_ne_bytes());
        out.extend(interface.as_bytes());
        out.resize(out.len() + 4 - interface.len() % 4, 0);
        out.extend(version.to_ne_bytes());
        out
    }

    fn word(bytes: &[u8], index: usize) -> u32 {
        let start = index * 4;
        u32::from_ne_bytes([
            bytes[start],
            bytes[start + 1],
            bytes[start + 2],
            bytes[start + 3],
        ])
    }

    /// Serves one client: enough of `wl_display`, `wl_registry`,
    /// `zxdg_output_manager_v1` and `wl_callback` for [`query`].
    fn serve(mut stream: UnixStream, script: Script) {
        let record = |request| {
            if let Some(log) = &script.requests {
                log.send(request).unwrap();
            }
        };
        let mut registry = 0;
        let mut manager = 0;
        let mut syncs = 0;
        let mut modes = script.modes.iter();
        let mut next_logical = script.logical.iter();
        let mut pending = Vec::new();
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            while buffer.len() < 8 || buffer.len() < (word(&buffer, 1) >> 16) as usize {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => return,
                    Ok(read) => buffer.extend(&chunk[..read]),
                }
            }
            let size = (word(&buffer, 1) >> 16) as usize;
            let request: Vec<u8> = buffer.drain(..size).collect();
            let (object, opcode) = (word(&request, 0), word(&request, 1) & 0xffff);
            match (object, opcode) {
                // wl_display.sync: flush what is pending, then answer.
                (1, 0) => {
                    record(Request::Sync);
                    syncs += 1;
                    if script.hang_up_at_sync == Some(syncs) {
                        return;
                    }
                    if script.stall_at_sync == Some(syncs) {
                        stream
                            .set_read_timeout(Some(Duration::from_secs(3)))
                            .unwrap();
                        let _ = std::io::copy(&mut stream, &mut std::io::sink());
                        return;
                    }
                    pending.extend(message(word(&request, 2), 0, &0u32.to_ne_bytes()));
                    if stream.write_all(&pending).is_err() {
                        return;
                    }
                    pending.clear();
                }
                // wl_display.get_registry: announce every global.
                (1, 1) => {
                    registry = word(&request, 2);
                    record(Request::Registry(registry));
                    for (index, interface) in script.globals.iter().enumerate() {
                        let version = match *interface {
                            "wl_output" if !script.modes.is_empty() => 4,
                            "zxdg_output_manager_v1" => script.xdg_version.unwrap_or(1),
                            _ => 1,
                        };
                        let args = global_args(index as u32 + 1, interface, version);
                        pending.extend(message(registry, 0, &args));
                    }
                }
                // wl_registry.bind: the last word is the new object's id.
                (object, 0) if object == registry => {
                    let len = word(&request, 3) as usize;
                    let id = word(&request, request.len() / 4 - 1);
                    match std::str::from_utf8(&request[16..16 + len - 1]).unwrap() {
                        "zxdg_output_manager_v1" => manager = id,
                        "wl_output" => {
                            if let Some((name, width, height)) = modes.next() {
                                let args = global_args(0, name, 0);
                                pending.extend(message(id, 4, &args[4..args.len() - 4]));
                                let mode = [
                                    1i32.to_ne_bytes(),
                                    width.to_ne_bytes(),
                                    height.to_ne_bytes(),
                                    60_000i32.to_ne_bytes(),
                                ]
                                .concat();
                                pending.extend(message(id, 1, &mode));
                            }
                        }
                        _ => {}
                    }
                }
                // zxdg_output_manager_v1.get_xdg_output.
                (object, 1) if object == manager => {
                    let (xdg, wl) = (word(&request, 2), word(&request, 3));
                    record(Request::Logical { wl, xdg });
                    if let Some((x, y, width, height)) = next_logical.next() {
                        let position = [x.to_ne_bytes(), y.to_ne_bytes()].concat();
                        let size = [width.to_ne_bytes(), height.to_ne_bytes()].concat();
                        pending.extend(message(xdg, 0, &position));
                        pending.extend(message(xdg, 1, &size));
                        if !script.modes.is_empty() {
                            pending.extend(message(wl, 2, &[]));
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn query_script(script: Script) -> anyhow::Result<Option<(Compositor, Vec<OutputRect>)>> {
        query_script_for(script, true)
    }

    fn query_script_for(
        script: Script,
        named: bool,
    ) -> anyhow::Result<Option<(Compositor, Vec<OutputRect>)>> {
        with_compositor(script, |connection| {
            let mut client = Client::open(connection, Report::default(), None).context(UNASKED)?;
            query_on(&mut client, named, None)
        })
    }

    fn with_compositor<T>(script: Script, run: impl FnOnce(Connection) -> T) -> T {
        let (client, server) = UnixStream::pair().unwrap();
        let compositor = std::thread::spawn(move || serve(server, script));
        let connection = Connection::from_backend(Backend::connect(client).unwrap());
        let result = run(connection);
        compositor.join().unwrap();
        result
    }

    const KWIN_GLOBALS: [&str; 4] = [
        "kde_output_device_v2",
        "wl_output",
        "wl_output",
        "zxdg_output_manager_v1",
    ];

    #[cfg(feature = "portal-input")]
    #[test]
    fn window_click_centre_uses_the_first_logical_output_and_its_signed_origin() {
        let mut script = Script {
            globals: KWIN_GLOBALS.to_vec(),
            modes: vec![("eDP-1", 3840, 2160), ("DP-1", 1280, 720)],
            logical: vec![(-1920, -120, 1920, 1080), (0, 0, 1280, 720)],
            ..Script::default()
        };
        assert_eq!(
            with_compositor(script.clone(), first_output_centre).unwrap(),
            (-960, 420)
        );
        // Never mix a logical position with a physical mode.
        script.logical[0].2 = 0;
        assert!(with_compositor(script, first_output_centre).is_err());
    }

    #[cfg(feature = "portal-input")]
    #[test]
    fn window_click_centre_falls_back_to_the_current_mode_without_xdg_output() {
        let mut script = Script {
            globals: vec!["wl_output"],
            modes: vec![("DP-1", 1366, 768)],
            ..Script::default()
        };
        assert_eq!(
            with_compositor(script.clone(), first_output_centre).unwrap(),
            (683, 384)
        );
        script.modes.clear();
        assert_eq!(
            with_compositor(script, first_output_centre).unwrap(),
            (0, 0)
        );
    }

    #[test]
    fn query_reads_every_output_of_kwin() {
        let (compositor, outputs) = query_script(Script {
            globals: KWIN_GLOBALS.to_vec(),
            logical: vec![(864, 0, 1920, 1080), (-100, 50, 1280, 720)],
            ..Script::default()
        })
        .unwrap()
        .unwrap();
        assert_eq!(compositor, Compositor::KWin);
        let frame = frame_of(Compositor::KWin, &outputs).unwrap();
        assert_eq!(
            (frame.x, frame.y, frame.width, frame.height),
            (-100, 0, 2884, 1080)
        );
    }

    #[test]
    fn wlroots_named_capture_uses_the_connector_layout_without_changing_the_default_copy() {
        let mut script = Script {
            globals: vec![
                "zwlr_screencopy_manager_v1",
                "wl_output",
                "wl_output",
                "zxdg_output_manager_v1",
            ],
            logical: vec![(0, 0, 1920, 1080), (-1280, -120, 1280, 720)],
            modes: vec![("HEADLESS-1", 3840, 2160), ("DP-1", 1280, 720)],
            ..Script::default()
        };
        assert_eq!(query_script_for(script.clone(), false).unwrap(), None);
        let (compositor, outputs) = query_script(script.clone()).unwrap().unwrap();
        assert_eq!(compositor, Compositor::Wlroots);
        let frame = frame_of(compositor, &outputs).unwrap();
        assert_eq!(frame.bounds(), (-1280, -120, 3200, 1200));
        assert_eq!(frame.output("HEADLESS-1").unwrap().scale, 2.);
        let dp = frame.output("DP-1").unwrap();
        assert_eq!(dp.bounds(), (-1280, -120, 1280, 720));
        assert_eq!(dp.scale, 1.);
        assert!(frame.output("disconnected").is_err());
        script.modes.pop();
        let (_, active) = query_script(script.clone()).unwrap().unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].name, "HEADLESS-1");
        script.modes.clear();
        assert_eq!(query_script(script).unwrap(), None);
    }

    #[test]
    fn a_compositor_that_is_neither_kwin_nor_mutter_has_no_layout_here() {
        let outputs = query_script(Script {
            globals: vec!["wl_output", "zxdg_output_manager_v1"],
            ..Script::default()
        })
        .unwrap();
        assert_eq!(outputs, None);
    }

    /// What GNOME Shell 48 announces, in its order, up to the protocols that
    /// matter here.
    const MUTTER_GLOBALS: [&str; 5] = [
        "wl_compositor",
        "wl_output",
        "zxdg_output_manager_v1",
        "xdg_wm_base",
        "gtk_shell1",
    ];

    fn frame_display(test: &str, desktops: &[Option<&str>]) -> Option<UnixListener> {
        if std::env::var_os("CUA_TEST_CHILD").is_some() {
            return Some(UnixListener::bind(std::env::var_os("WAYLAND_DISPLAY").unwrap()).unwrap());
        }
        for desktop in desktops {
            let dir = tempfile::tempdir().unwrap();
            let mut child = test_env::child(test, dir.path());
            child
                .env("WAYLAND_DISPLAY", dir.path().join("wayland-7"))
                .env("SWAYSOCK", dir.path().join("stale.sock"));
            if let Some(desktop) = desktop {
                child.env("XDG_CURRENT_DESKTOP", desktop);
            }
            test_env::assert_passes(&mut child);
        }
        None
    }

    #[test]
    fn desktop_frame_times_out_at_either_sync_and_retries() {
        let test =
            "wayland::logical_layout::tests::desktop_frame_times_out_at_either_sync_and_retries";
        let Some(display) = frame_display(test, &[None]) else {
            return;
        };
        let server = std::thread::spawn(move || {
            for sync in [1, 2] {
                serve(
                    display.accept().unwrap().0,
                    Script {
                        globals: MUTTER_GLOBALS.to_vec(),
                        stall_at_sync: Some(sync),
                        ..Script::default()
                    },
                );
            }
        });
        for _ in 0..2 {
            let start = Instant::now();
            let error = desktop_frame().unwrap_err();
            assert!(start.elapsed() < Duration::from_millis(1500));
            let message = format!("{error:#}");
            assert!(
                message.contains("Wayland compositor did not answer a round trip in time"),
                "{message}"
            );
            assert!(!message.contains("niri"), "{message}");
            assert!(CACHE.lock().unwrap().is_none());
        }
        server.join().unwrap();
    }

    #[test]
    fn desktop_frame_probes_wlroots_only_once() {
        let test = "wayland::logical_layout::tests::desktop_frame_probes_wlroots_only_once";
        let Some(display) = frame_display(test, &[None]) else {
            return;
        };
        let server = std::thread::spawn(move || {
            serve(
                display.accept().unwrap().0,
                Script {
                    globals: vec![
                        "zwlr_screencopy_manager_v1",
                        "wl_output",
                        "zxdg_output_manager_v1",
                    ],
                    ..Script::default()
                },
            );
            display
        });
        assert!(desktop_frame().unwrap().is_none());
        assert!(matches!(*CACHE.lock().unwrap(), Some(None)));
        let display = server.join().unwrap();
        assert!(desktop_frame().unwrap().is_none());
        display.set_nonblocking(true).unwrap();
        assert_eq!(
            display.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn desktop_frame_tracks_live_outputs_without_extra_syncs_and_reconnects() {
        use Request::*;
        let test = "wayland::logical_layout::tests::desktop_frame_tracks_live_outputs_without_extra_syncs_and_reconnects";
        let Some(display) = frame_display(test, &[Some("GNOME-Classic"), None, Some("KDE")]) else {
            return;
        };
        let (log, requests) = std::sync::mpsc::channel();
        let (connected, sockets) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let mut globals = MUTTER_GLOBALS.to_vec();
            if std::env::var("XDG_CURRENT_DESKTOP").as_deref() == Ok("KDE") {
                globals = vec![
                    "kde_output_device_v2",
                    "wl_output",
                    "zxdg_output_manager_v1",
                ];
            }
            for origin in [-1280, 300] {
                let (stream, _) = display.accept().unwrap();
                connected.send(stream.try_clone().unwrap()).unwrap();
                serve(
                    stream,
                    Script {
                        globals: globals.clone(),
                        xdg_version: Some(3),
                        modes: vec![("DP-1", 1280, 720)],
                        logical: vec![(origin, 75, 1280, 720), (-1000, 25, 920, 800)],
                        requests: Some(log.clone()),
                        ..Script::default()
                    },
                );
            }
            display
        });
        let bounds = || desktop_frame().unwrap().unwrap().bounds();
        let seen = || requests.try_iter().collect::<Vec<_>>();
        assert_eq!(bounds(), (-1280, 75, 1280, 720));
        let mut socket = sockets.try_recv().unwrap();
        let [Registry(registry), Sync, Logical { wl, xdg }, Sync] = seen()[..] else {
            panic!("expected registry and initial logical output");
        };
        for _ in 0..3 {
            assert_eq!(bounds(), (-1280, 75, 1280, 720));
        }
        assert!(seen().is_empty());
        let position = [(-80i32).to_ne_bytes(), (-75i32).to_ne_bytes()].concat();
        socket.write_all(&message(xdg, 0, &position)).unwrap();
        socket.write_all(&message(wl, 2, &[])).unwrap();
        assert_eq!(bounds(), (-80, -75, 1280, 720));
        assert!(seen().is_empty());

        let position = [50i32.to_ne_bytes(), 60i32.to_ne_bytes()].concat();
        socket.write_all(&message(xdg, 0, &position)).unwrap();
        socket
            .write_all(&message(registry, 0, &global_args(42, "wl_output", 4)))
            .unwrap();
        assert_eq!(bounds(), (-1000, -75, 2200, 900));
        assert!(matches!(seen()[..], [Logical { .. }, Sync]));
        socket
            .write_all(&message(registry, 1, &42u32.to_ne_bytes()))
            .unwrap();
        assert_eq!(bounds(), (-80, -75, 1280, 720));
        socket.write_all(&message(wl, 2, &[])).unwrap();
        assert_eq!(bounds(), (50, 60, 1280, 720));
        assert!(seen().is_empty());
        assert!(sockets.try_recv().is_err());

        socket.shutdown(std::net::Shutdown::Both).unwrap();
        assert_eq!(bounds(), (300, 75, 1280, 720));
        assert!(matches!(
            seen()[..],
            [Registry(_), Sync, Logical { .. }, Sync]
        ));
        assert_eq!(bounds(), (300, 75, 1280, 720));
        assert!(seen().is_empty());
        *CACHE.lock().unwrap() = None;
        let display = server.join().unwrap();
        display.set_nonblocking(true).unwrap();
        assert_eq!(
            display.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn desktop_frame_waits_for_the_negotiated_done_event() {
        use Request::*;
        let test =
            "wayland::logical_layout::tests::desktop_frame_waits_for_the_negotiated_done_event";
        let Some(display) = frame_display(test, &[None]) else {
            return;
        };
        let (log, requests) = std::sync::mpsc::channel();
        let (connected, sockets) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            for version in 1..=3 {
                let (stream, _) = display.accept().unwrap();
                connected.send(stream.try_clone().unwrap()).unwrap();
                serve(
                    stream,
                    Script {
                        globals: MUTTER_GLOBALS.to_vec(),
                        xdg_version: Some(version),
                        // A v1 wl_output has no done event, even on the initial round trip.
                        modes: if version == 1 {
                            vec![]
                        } else {
                            vec![("DP-1", 1280, 720)]
                        },
                        logical: vec![(20, 40, 1280, 720)],
                        requests: Some(log.clone()),
                        ..Script::default()
                    },
                );
            }
        });
        let frame = || desktop_frame().unwrap().unwrap();
        for (version, scale) in [(1, 1.0), (2, 2.0), (3, 3.0)] {
            let initial = frame();
            assert_eq!(initial.bounds(), (20, 40, 1280, 720));
            let mut socket = sockets.try_recv().unwrap();
            let [Registry(_), Sync, Logical { wl, xdg }, Sync] =
                requests.try_iter().collect::<Vec<_>>()[..]
            else {
                panic!("expected registry and initial logical output");
            };
            let position = [(-400i32).to_ne_bytes(), 120i32.to_ne_bytes()].concat();
            socket.write_all(&message(xdg, 0, &position)).unwrap();
            assert_eq!(frame(), initial);
            if version == 2 {
                socket.write_all(&message(wl, 2, &[])).unwrap();
                assert_eq!(frame(), initial);
            }
            let size = [640i32.to_ne_bytes(), 360i32.to_ne_bytes()].concat();
            socket.write_all(&message(xdg, 1, &size)).unwrap();
            assert_eq!(frame(), initial);
            socket.write_all(&message(xdg, 2, &[])).unwrap();
            if version == 3 {
                assert_eq!(frame(), initial);
                let mode = [1i32, 1920, 1080, 60_000].map(i32::to_ne_bytes).concat();
                socket.write_all(&message(wl, 1, &mode)).unwrap();
                assert_eq!(frame(), initial);
                socket.write_all(&message(wl, 2, &[])).unwrap();
            }
            let updated = frame();
            assert_eq!(updated.bounds(), (-400, 120, 640, 360));
            assert_eq!(updated.scale, scale);
            assert!(requests.try_recv().is_err());
            *CACHE.lock().unwrap() = None;
        }
        server.join().unwrap();
    }

    #[test]
    fn desktop_frame_discards_a_connection_that_stalls_during_hotplug() {
        let test = "wayland::logical_layout::tests::desktop_frame_discards_a_connection_that_stalls_during_hotplug";
        let Some(display) = frame_display(test, &[None]) else {
            return;
        };
        let (log, requests) = std::sync::mpsc::channel();
        let (connected, socket) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let (stream, _) = display.accept().unwrap();
            connected.send(stream.try_clone().unwrap()).unwrap();
            serve(
                stream,
                Script {
                    globals: MUTTER_GLOBALS.to_vec(),
                    logical: vec![(0, 0, 1280, 720)],
                    requests: Some(log),
                    stall_at_sync: Some(3),
                    ..Script::default()
                },
            );
            serve(
                display.accept().unwrap().0,
                Script {
                    globals: MUTTER_GLOBALS.to_vec(),
                    logical: vec![(200, 0, 1280, 720)],
                    ..Script::default()
                },
            );
        });
        assert_eq!(desktop_frame().unwrap().unwrap().x, 0);
        let Request::Registry(registry) = requests.try_recv().unwrap() else {
            unreachable!()
        };
        socket
            .try_recv()
            .unwrap()
            .write_all(&message(registry, 0, &global_args(42, "wl_output", 4)))
            .unwrap();
        let error = desktop_frame().unwrap_err();
        assert!(
            format!("{error:#}").contains("Wayland compositor did not answer a round trip in time")
        );
        assert!(CACHE.lock().unwrap().is_none());
        assert_eq!(desktop_frame().unwrap().unwrap().x, 200);
        *CACHE.lock().unwrap() = None;
        server.join().unwrap();
    }

    #[test]
    fn query_reads_the_logical_layout_of_mutter() {
        // One 3840x2160 output at 150%, as `gdctl` sets it.
        let (compositor, outputs) = query_script(Script {
            globals: MUTTER_GLOBALS.to_vec(),
            logical: vec![(0, 0, 2560, 1440)],
            ..Script::default()
        })
        .unwrap()
        .unwrap();
        assert_eq!(compositor, Compositor::Mutter);
        let frame = frame_of(compositor, &outputs).unwrap();
        assert_eq!(
            (frame.x, frame.y, frame.width, frame.height),
            (0, 0, 2560, 1440)
        );
    }

    #[test]
    fn phoc_is_not_taken_for_mutter() {
        // phoc (Phosh) announces gtk_shell1 next to the wlroots protocols.
        let outputs = query_script(Script {
            globals: vec![
                "wl_output",
                "zxdg_output_manager_v1",
                "gtk_shell1",
                "zwlr_layer_shell_v1",
            ],
            ..Script::default()
        })
        .unwrap();
        assert_eq!(outputs, None);
    }

    #[test]
    fn mutter_without_xdg_output_is_an_error_not_the_physical_frame() {
        let error = query_script(Script {
            globals: vec!["wl_output", "gtk_shell1"],
            ..Script::default()
        })
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "GNOME Mutter did not announce zxdg_output_manager_v1"
        );
    }

    #[test]
    fn kwin_without_xdg_output_is_an_error_not_the_physical_frame() {
        let error = query_script(Script {
            globals: vec!["kde_output_device_registry_v2", "wl_output"],
            ..Script::default()
        })
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "KWin did not announce zxdg_output_manager_v1"
        );
    }

    #[test]
    fn a_kwin_connection_lost_mid_read_is_an_error_not_the_physical_frame() {
        let error = query_script(Script {
            globals: KWIN_GLOBALS.to_vec(),
            hang_up_at_sync: Some(2),
            ..Script::default()
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "KWin's output layout could not be read");
    }

    #[test]
    fn a_compositor_lost_before_its_globals_is_an_error_not_a_non_kwin_session() {
        let error = query_script(Script {
            globals: KWIN_GLOBALS.to_vec(),
            hang_up_at_sync: Some(1),
            ..Script::default()
        })
        .unwrap_err();
        assert_eq!(error.to_string(), UNASKED);
    }
}
