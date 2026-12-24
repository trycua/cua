// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_core::{action_record::ActionTransport, os_backend::FrameReadback};
pub(super) fn set_frame(
    input: cua_driver_contract::SetWindowFrameInput,
) -> Result<FrameReadback, String> {
    if crate::wayland::is_wayland() {
        return Err("this Wayland compositor exposes no protocol that permits a client to set another top-level window's geometry".into());
    }
    let to_i32 = |name: &str, value: f64| -> Result<i32, String> {
        let rounded = value.round();
        if rounded < i32::MIN as f64 || rounded > i32::MAX as f64 {
            Err(format!("{name} is out of range for an X11 coordinate"))
        } else {
            Ok(rounded as i32)
        }
    };
    let to_u32 = |name: &str, value: f64| -> Result<u32, String> {
        let rounded = value.round();
        if rounded < 1.0 || rounded > u32::MAX as f64 {
            Err(format!("{name} is out of range for an X11 size"))
        } else {
            Ok(rounded as u32)
        }
    };
    let x = to_i32("x", input.x)?;
    let y = to_i32("y", input.y)?;
    let width = to_u32("width", input.width)?;
    let height = to_u32("height", input.height)?;
    let window_id = input.window_id;
    let pid = input.pid;
    let before = crate::x11::list_windows(Some(pid))
        .into_iter()
        .find(|window| window.xid == window_id)
        .map(|window| (window.x, window.y, window.width, window.height));
    let (observed, confirmed, mutation_error) =
        crate::x11::set_window_frame(window_id, pid, x, y, width, height)
            .map_err(|error| error.to_string())?;
    let observed_frame = observed.map(|window| (window.x, window.y, window.width, window.height));
    let changed = observed_frame.is_some_and(|observed| before != Some(observed));
    let observed = observed_frame;
    let requested = (x, y, width, height);
    Ok(FrameReadback {
        transport: ActionTransport::LinuxX11ConfigureWindow,
        confirmed,
        changed,
        evidence: observed.map(|_| {
            if confirmed {
                "X11 geometry readback matched the requested frame"
            } else {
                "X11 geometry readback did not match the requested frame"
            }
        }),
        detail: format!(
            "requested={requested:?} observed={observed:?} mutation_error={mutation_error:?}"
        ),
    })
}
