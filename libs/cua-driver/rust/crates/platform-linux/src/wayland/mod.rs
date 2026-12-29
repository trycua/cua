// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Native-Wayland backend.
//!
//! Used when the native backend is on under a Wayland compositor.
//! Enumerates toplevels via `zwlr_foreign_toplevel_manager_v1` or the generic
//! staging `ext_foreign_toplevel_list_v1`, captures per-output screenshots via
//! `zwlr_screencopy_manager_v1` + `wl_shm` (native — `grim` remains a
//! fallback), and synthesises pointer / scroll / drag input via
//! `zwlr_virtual_pointer_v1`. Window-scoped screenshots copy the toplevel
//! itself where `ext_foreign_toplevel_image_capture_source_manager_v1` names
//! it; otherwise they use output crops only for visible, compositor-attested
//! surfaces and return a typed identity error.

mod activation;
pub(crate) mod agent_seat;
mod capture;
pub(crate) mod compositor;
mod compositor_peer;
mod connection;
mod cua_compositor;
mod cua_compositor_capture;
mod dynamic_library;
pub mod ext_screencopy;
pub mod ext_toplevel;
mod foreign_toplevel;
mod frame;
pub(crate) mod gate;
mod geometry;
pub mod hyprland;
pub mod hyprland_capture;
mod hyprland_compatibility;
pub mod hyprland_input;
mod identity;
pub mod keyboard_route;
mod kwin;
pub mod kwin_access;
pub mod kwin_capture;
mod kwin_gate;
pub mod kwin_helper;
#[cfg(feature = "portal-input")]
mod kwin_keystate;
mod layout;
// RemoteDesktop/libei input is portable and ships in release binaries.
#[cfg(feature = "portal-input")]
pub mod libei;
#[cfg(feature = "portal-input")]
mod libei_input;
// PipeWire ScreenCast capture backs the portal video route for compositors
// without wlr-screencopy (KDE/KWin).
#[cfg(feature = "portal-capture")]
pub(crate) mod libpipewire;
pub(crate) mod logical_layout;
pub mod niri;
pub(crate) mod overlay;
#[cfg(feature = "portal-capture")]
mod pipewire_abi;
mod pointer;
pub(crate) mod portal;
#[cfg(feature = "portal-capture")]
pub(crate) mod portal_screencast;
pub mod portal_screenshot;
mod primary_seat;
#[cfg(any(feature = "portal-input", test))]
mod region_route;
pub(crate) mod seat_input;
pub(crate) mod shell_cursor;
pub mod shell_helper;
mod shm;
#[cfg(feature = "portal-capture")]
pub(crate) mod spa_pod;
pub mod sway_ipc;
mod text_keys;
pub mod umbriel_ipc;
mod virtual_keyboard;
pub(crate) mod window_tree;
mod windows;
mod xkb;

pub use crate::desktop::ENABLE_WAYLAND_ENV;
pub use activation::activate_window;
pub use capture::is_surface_identity_unproven;
pub(crate) use capture::{preview_window, WindowMinimized};
pub use connection::{probe_managers, WaylandManagers};
pub(crate) use cua_compositor::inject_target_for_window;
pub use cua_compositor::{
    inject_accessibility_offset, inject_click, inject_drag, inject_hotkey, inject_parallel_drags,
    inject_press_key, inject_scroll, inject_type_text, is_inject_mode, InjectDrag,
};
pub use gate::AimedPoint;
pub(crate) use identity::without_popups;
pub use identity::{
    observed_window_origin, remember_observed_window_origins, window_was_listed_for_pid,
};
pub(crate) use keyboard_route::text_pacing;
pub use keyboard_route::{
    hotkey_focused, press_key_focused, type_text_focused, type_text_focused_paced,
};
pub use layout::DesktopInputSpace;
pub(crate) use layout::{desktop_layout, ipc_layout, screen_report};
#[cfg(test)]
pub(crate) use pointer::tests::vptr_output_mode_tests as fake_pointer;
pub(crate) use pointer::{click_focused, element_pointer_gap, PointerButton};
pub use pointer::{drag, last_synth_cursor_pos, scroll, scroll_at};
pub(crate) use text_keys::NOTHING_TYPED;
pub(crate) use windows::{
    focused_pid, list_windows_checked_with_note, window_for_recording, window_pid,
};
pub use windows::{
    list_windows_checked, list_windows_dispatch, window_geometry, window_local_to_output,
    wm_class_dispatch,
};

/// Whether the GNOME/KDE RemoteDesktop + libei input backend is compiled in.
pub const PORTAL_INPUT_ENABLED: bool = cfg!(feature = "portal-input");

/// True when this session takes the native Wayland backend
/// ([`crate::desktop::Desktop::Wayland`]).
///
/// The Wayland backend covers toplevel enumeration, per-output capture
/// (native screencopy + a `grim` fallback), and virtual-pointer /
/// virtual-keyboard input via the wlroots protocols, with an adapter for each
/// compositor it is verified on: Hyprland, GNOME, KDE, Sway, niri and the Cua
/// compositors. It is on by default there and off on any other compositor;
/// `CUA_DRIVER_RS_ENABLE_WAYLAND` overrides that either way.
///
/// GNOME and KDE export `DISPLAY` for XWayland even when the target and the
/// desktop are native Wayland, so `DISPLAY` never disables Wayland. Input
/// chooses wlroots or libei/portal from live compositor capabilities inside
/// the `wayland::*` input functions.
pub fn is_wayland() -> bool {
    matches!(
        crate::desktop::desktop(),
        crate::desktop::Desktop::Wayland(_)
    )
}

/// Reason string when X11 input injection cannot possibly work, so callers
/// **fail loudly** instead of falling through to an X11 path that no-ops yet
/// reports success. Triggers only on a *pure* Wayland session — `WAYLAND_DISPLAY`
/// set, no X11 `DISPLAY` — with the native-Wayland backend off (so
/// [`is_wayland`] is false and the X11 path would be chosen). XWayland sessions
/// (where `DISPLAY` is set) and X11 sessions return `None` and proceed normally.
/// See #1921.
pub fn wayland_input_unavailable_reason() -> Option<String> {
    if matches!(
        crate::desktop::desktop(),
        crate::desktop::Desktop::XWayland(_)
    ) && std::env::var_os("DISPLAY").is_none()
    {
        Some(format!(
            "input cannot be delivered: pure Wayland session (no X11 DISPLAY) and \
             the native Wayland backend is off. Set {}=1 to turn it on, or run the \
             target under XWayland so an X11 DISPLAY is available.",
            ENABLE_WAYLAND_ENV
        ))
    } else {
        None
    }
}

/// `wayland-<number>`, as a compositor names its own socket.
fn is_wayland_socket_name(name: &str) -> bool {
    name.strip_prefix("wayland-")
        .is_some_and(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
}

fn wl_sockets(dir: &str) -> std::collections::HashSet<String> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| is_wayland_socket_name(name))
        .collect()
}

/// `command` cut off from this process's standard streams.
fn silent(command: &mut std::process::Command) -> &mut std::process::Command {
    let null = std::process::Stdio::null;
    command.stdin(null()).stdout(null()).stderr(null())
}

/// The base directory `variable` names, else `default` in the home directory.
fn xdg_home(variable: &str, default: &str) -> Option<std::path::PathBuf> {
    std::env::var_os(variable)
        .filter(|dir| !dir.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| Some(std::path::PathBuf::from(std::env::var_os("HOME")?).join(default)))
}

/// "Bring your own compositor": if `CUA_WAYLAND_NEST` is set, spawn a private
/// **headless wlroots compositor** (labwc by default) and point this process —
/// and therefore every app it launches (`launch_app`), every capture (`grim`),
/// and all enumeration/injection — at it via `WAYLAND_DISPLAY`. This lets
/// cua-driver automate apps in its **own** Wayland session on ANY host,
/// including KDE (kwin) and GNOME (mutter) which expose no client protocols for
/// this, without ever touching the host compositor or its focus. Idempotent.
pub fn ensure_nested_session() {
    use std::sync::OnceLock;
    static DONE: OnceLock<()> = OnceLock::new();
    if std::env::var_os("CUA_WAYLAND_NEST").is_none() {
        return;
    }
    DONE.get_or_init(|| {
        let xdg = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/run/user/0".into());
        let comp = std::env::var("CUA_WAYLAND_NEST_COMPOSITOR").unwrap_or_else(|_| "labwc".into());
        let before = wl_sockets(&xdg);
        let mut command = std::process::Command::new(&comp);
        command
            .env("WLR_BACKENDS", "headless")
            .env("WLR_RENDERER", "pixman")
            .env("WLR_RENDERER_ALLOW_SOFTWARE", "1")
            .env("WLR_LIBINPUT_NO_DEVICES", "1")
            .env("WLR_HEADLESS_OUTPUTS", "1")
            .env_remove("WAYLAND_DISPLAY") // headless: do not nest into the host compositor
            .env_remove("DISPLAY");
        match silent(&mut command).spawn() {
            Ok(child) => {
                std::mem::forget(child); // keep the compositor alive for our lifetime
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
                loop {
                    if let Some(sock) = wl_sockets(&xdg).difference(&before).min().cloned() {
                        std::env::set_var("WAYLAND_DISPLAY", &sock);
                        std::env::remove_var("DISPLAY");
                        crate::desktop::reclassify();
                        // Publish the nested socket so external tools (e.g. a
                        // `grim` recorder) can target the same session we drive.
                        let _ = std::fs::write(format!("{xdg}/.cua-nested-display"), &sock);
                        tracing::info!("cua nested compositor '{comp}' up: WAYLAND_DISPLAY={sock}");
                        break;
                    }
                    if std::time::Instant::now() >= deadline {
                        tracing::error!(
                            "cua nested compositor '{comp}': no Wayland socket appeared"
                        );
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(200));
                }
            }
            Err(e) => tracing::error!("cua nested compositor '{comp}' spawn failed: {e}"),
        }
    });
}

/// Retain a real in-flight operation for the worker cancellation tests.
#[cfg(test)]
async fn admitted_worker() -> (
    cua_driver_core::wire::Wire,
    String,
    cua_driver_core::session::WorkerLease,
) {
    use cua_driver_core::{
        protocol::ToolResult,
        session,
        wire::{ToolDef, Wire},
    };
    let mut wire = Wire::new();
    wire.narrow(&cua_driver_core::Restrictions::parse("allow: [worker]").unwrap());
    let (send, recv) = tokio::sync::oneshot::channel();
    let send = std::sync::Mutex::new(Some(send));
    wire.register_call_handler(
        ToolDef {
            name: "worker".into(),
            description: String::new(),
            input_schema: serde_json::json!({"type":"object"}),
            read_only: true,
            destructive: false,
            idempotent: false,
            open_world: false,
        },
        move |call, _, _| {
            let id = call.session().unwrap();
            let lease = session::retain_worker(id, id).unwrap();
            send.lock()
                .unwrap()
                .take()
                .unwrap()
                .send(lease)
                .ok()
                .unwrap();
            async { ToolResult::text("ok") }
        },
    );
    let _ = wire
        .invoke("worker", serde_json::json!({"session":"test-worker"}))
        .await;
    let id = wire.runtime_session_key("test-worker");
    (wire, id, recv.await.unwrap())
}
