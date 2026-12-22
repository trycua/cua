// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::{DesktopFrame, FrameOutput, LayoutSnapshot, Output, Provider};
use anyhow::{ensure, Result};
use x11rb::{
    connection::{Connection, RequestConnection},
    protocol::randr::{self, ConnectionExt},
    rust_connection::RustConnection,
};

pub(super) fn read() -> Result<LayoutSnapshot> {
    let (conn, index) = RustConnection::connect(None)
        .map_err(|e| anyhow::anyhow!("{e}{}", crate::no_display_hint()))?;
    let root = &conn.setup().roots[index];
    let width = u32::from(root.width_in_pixels);
    let height = u32::from(root.height_in_pixels);
    ensure!(
        width > 0 && height > 0,
        "X11 connected but reports a 0x0 root screen — no usable display geometry.{}",
        crate::no_display_hint()
    );
    let mut outputs = Vec::new();
    if conn
        .extension_information(randr::X11_EXTENSION_NAME)?
        .is_some()
    {
        let version = conn.randr_query_version(1, 3)?.reply()?;
        if (version.major_version, version.minor_version) >= (1, 3) {
            let resources = conn
                .randr_get_screen_resources_current(root.root)?
                .reply()?;
            for id in resources.outputs {
                let output = conn
                    .randr_get_output_info(id, resources.config_timestamp)?
                    .reply()?;
                ensure!(
                    output.status == randr::SetConfig::SUCCESS,
                    "layout_changed: X11 outputs changed"
                );
                if output.crtc == 0 {
                    continue;
                }
                let crtc = conn
                    .randr_get_crtc_info(output.crtc, resources.config_timestamp)?
                    .reply()?;
                ensure!(
                    crtc.status == randr::SetConfig::SUCCESS,
                    "layout_changed: X11 mode changed"
                );
                if crtc.mode == 0 {
                    continue;
                }
                let rect = FrameOutput {
                    name: String::from_utf8_lossy(&output.name).into_owned(),
                    x: crtc.x.into(),
                    y: crtc.y.into(),
                    width: crtc.width.into(),
                    height: crtc.height.into(),
                };
                let mode = resources
                    .modes
                    .iter()
                    .find(|m| m.id == crtc.mode)
                    .map_or((rect.width, rect.height), |m| {
                        (m.width.into(), m.height.into())
                    });
                outputs.push(Output {
                    rect,
                    scale: 1.0,
                    transform: u32::from(u16::from(crtc.rotation)),
                    powered: true,
                    mode,
                });
            }
        }
    }
    let provider = if outputs.is_empty() {
        outputs.push(Output {
            rect: FrameOutput {
                name: "X11".into(),
                x: 0,
                y: 0,
                width,
                height,
            },
            mode: (width, height),
            transform: 0,
            powered: true,
            scale: 1.0,
        });
        Provider::XRoot
    } else {
        Provider::RandR
    };
    let frame = DesktopFrame {
        x: 0,
        y: 0,
        width,
        height,
        scale: 1.0,
        outputs: outputs.iter().map(|o| o.rect.clone()).collect(),
    };
    LayoutSnapshot::new(provider, frame, outputs)
}
