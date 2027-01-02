// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The root remains the legacy X11 desktop. RandR names rectangles inside it.
use cua_driver_core::os::{Display, Monitor, Monitors};
use x11rb::{
    connection::Connection,
    protocol::randr::{self, ConnectionExt as _},
    rust_connection::RustConnection,
};

pub(super) fn display(with_outputs: bool) -> anyhow::Result<Display> {
    let (conn, screen) = RustConnection::connect(None)
        .map_err(|e| anyhow::anyhow!("{e}{}", crate::no_display_hint()))?;
    let root = &conn.setup().roots[screen];
    let (width, height) = (root.width_in_pixels, root.height_in_pixels);
    // WSLg and headless Xwayland can start without an attached output.
    anyhow::ensure!(
        width > 0 && height > 0,
        "X11 connected but reports a 0x0 root screen — no usable display geometry.{}",
        crate::no_display_hint()
    );
    // A server without RandR can still capture and act on its whole root.
    let monitors = with_outputs
        .then(|| outputs(&conn, root.root).ok())
        .flatten()
        .filter(|outputs| !outputs.is_empty())
        .map(|outputs| Monitors {
            origin: (0, 0),
            all_displays: false,
            outputs,
        });
    Ok(Display {
        width: width.into(),
        height: height.into(),
        unit: "points",
        scale: 1.,
        monitors,
    })
}

fn outputs(conn: &RustConnection, root: u32) -> anyhow::Result<Vec<Monitor>> {
    let resources = conn.randr_get_screen_resources_current(root)?.reply()?;
    let primary = conn
        .randr_get_output_primary(root)?
        .reply()
        .ok()
        .map(|r| r.output);
    let timestamp = resources.config_timestamp;
    // Pipeline the reads. Use a single configuration timestamp throughout so a
    // hotplug cannot splice an old output name onto a new CRTC.
    let outputs = resources
        .outputs
        .into_iter()
        .map(|id| Ok((id, conn.randr_get_output_info(id, timestamp)?)))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let crtcs = resources
        .crtcs
        .into_iter()
        .map(|id| Ok((id, conn.randr_get_crtc_info(id, timestamp)?)))
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok(layout(
        primary,
        outputs
            .into_iter()
            .filter_map(|(id, reply)| Some((id, reply.reply().ok()?))),
        crtcs
            .into_iter()
            .filter_map(|(id, reply)| Some((id, reply.reply().ok()?))),
    ))
}

fn layout(
    primary: Option<u32>,
    outputs: impl IntoIterator<Item = (u32, randr::GetOutputInfoReply)>,
    crtcs: impl IntoIterator<Item = (u32, randr::GetCrtcInfoReply)>,
) -> Vec<Monitor> {
    let active: Vec<_> = crtcs
        .into_iter()
        .filter_map(|(id, c)| {
            (c.status == randr::SetConfig::SUCCESS && c.mode != 0 && c.width > 0 && c.height > 0)
                .then_some((id, c))
        })
        .collect();
    let mut monitors: Vec<_> = outputs
        .into_iter()
        .filter_map(|(id, output)| {
            if output.status != randr::SetConfig::SUCCESS
                || output.connection == randr::Connection::DISCONNECTED
            {
                return None;
            }
            let crtc = active
                .iter()
                .find(|(crtc, _)| *crtc == output.crtc)
                .map(|(_, c)| c);
            let name = String::from_utf8(output.name).ok()?;
            (!name.is_empty()).then(|| Monitor {
                name,
                primary: primary == Some(id),
                powered: crtc.is_some(),
                frame_origin: crtc.map(|c| (c.x.into(), c.y.into())),
                size: crtc.map(|c| (c.width.into(), c.height.into())),
                // XTEST, GetImage and CRTC extents all count root pixels.
                scale: 1.,
            })
        })
        .collect();
    monitors.sort_by_key(|m| !m.primary);
    monitors
}

#[test]
fn randr_joins_connectors_to_their_crtcs_and_lists_the_primary_first() {
    let connector = |name: &str, crtc, connection| randr::GetOutputInfoReply {
        name: name.as_bytes().to_vec(),
        crtc,
        connection,
        status: randr::SetConfig::SUCCESS,
        ..Default::default()
    };
    let mode = |x, y, width, height| randr::GetCrtcInfoReply {
        x,
        y,
        width,
        height,
        mode: 1,
        status: randr::SetConfig::SUCCESS,
        ..Default::default()
    };
    let connected = randr::Connection::CONNECTED;
    let monitors = layout(
        Some(2),
        [
            (1, connector("DP-2", 20, connected)),
            (2, connector("DP-1", 10, connected)),
            (3, connector("standby", 0, connected)),
            (4, connector("gone", 20, randr::Connection::DISCONNECTED)),
        ],
        [
            (10, mode(0, 0, 2560, 1440)),
            (20, mode(2560, 200, 1920, 1080)),
        ],
    );
    assert_eq!(monitors.len(), 3);
    assert!(monitors[0].primary);
    assert_eq!(monitors[0].name, "DP-1");
    assert_eq!(monitors[0].frame_origin, Some((0, 0)));
    assert_eq!(monitors[1].name, "DP-2");
    assert_eq!(
        (monitors[1].frame_origin, monitors[1].size),
        (Some((2560, 200)), Some((1920, 1080)))
    );
    assert!(monitors[1].powered);
    assert!(!monitors[2].powered);
    assert_eq!(monitors[2].frame_origin, None);
}
