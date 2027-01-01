// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Pointer and keyboard calls that go out through libei.

use super::gate::{expect_presses, passed};
use super::libei;
use super::logical_layout::first_output_centre;
use super::pointer::{record_synth_cursor, wheel, PointerButton};
use super::text_keys::{chord, key_to_evdev, Modifier};
use crate::input::Request;
use wayland_client::protocol::wl_pointer::Axis;
use wayland_client::Connection;

pub(super) fn libei_click(
    req: Request<'_>,
    x: i32,
    y: i32,
    count: u32,
    button: u8,
) -> anyhow::Result<()> {
    libei_click_with(req, x, y, count, button, || {
        first_output_centre(Connection::connect_to_env()?)
    })
}

fn libei_click_with(
    req: Request<'_>,
    x: i32,
    y: i32,
    count: u32,
    button: u8,
    centre: impl FnOnce() -> anyhow::Result<(i32, i32)>,
) -> anyhow::Result<()> {
    let (px, py) = if (x, y) == (0, 0) { centre()? } else { (x, y) };
    libei_click_point(req, px, py, count, button)
}

/// Click exactly at layout point `(x, y)`. Desktop-scope clicks use this: there
/// `(0, 0)` is a real pixel of the screenshot, not "the output centre".
pub(super) fn libei_click_point(
    req: Request<'_>,
    x: i32,
    y: i32,
    count: u32,
    button: u8,
) -> anyhow::Result<()> {
    let btn = PointerButton::from(button);
    libei::Input::MoveAbsolute {
        x: x as f64,
        y: y as f64,
    }
    .send(req)?;
    for i in 0..count.max(1) {
        if i > 0 {
            req.pause(std::time::Duration::from_millis(80));
        }
        libei::Input::Click {
            x: x as f64,
            y: y as f64,
            button: btn,
        }
        .send(req)?;
    }
    record_synth_cursor(x, y);
    Ok(())
}

pub(super) fn libei_scroll(req: Request<'_>, direction: &str, amount: u32) -> anyhow::Result<()> {
    // libei scroll is logical-unit deltas; mirror the wlroots ±10/tick step.
    let (dx, dy) = match wheel(direction)? {
        (Axis::HorizontalScroll, sign) => (f64::from(sign) * 10.0, 0.0),
        (_, sign) => (0.0, f64::from(sign) * 10.0),
    };
    for i in 0..amount.max(1) {
        if i > 0 {
            req.pause(std::time::Duration::from_millis(25));
        }
        libei::Input::Scroll { dx, dy }.send(req)?;
    }
    Ok(())
}

pub(super) fn libei_move_absolute(req: Request<'_>, x: i32, y: i32) -> anyhow::Result<()> {
    libei::Input::MoveAbsolute {
        x: x as f64,
        y: y as f64,
    }
    .send(req)?;
    record_synth_cursor(x, y);
    Ok(())
}

pub(super) fn libei_drag(
    req: Request<'_>,
    points: &[(i32, i32)],
    steps: u32,
    duration_ms: u64,
    button: u8,
) -> anyhow::Result<()> {
    anyhow::ensure!(points.len() >= 2, "libei drag requires at least 2 points");
    // ei_button exposes separate Press/Released states, so the libei worker can
    // hold the button across the interpolated motion — a genuine
    // press→move→release drag.
    let btn = PointerButton::from(button);
    let path: Vec<(f64, f64)> = points.iter().map(|&(x, y)| (x as f64, y as f64)).collect();
    let (to_x, to_y) = *points.last().expect("points has at least 2 entries");
    libei::Input::Drag {
        path,
        steps,
        duration_ms,
        button: btn,
    }
    .send(req)?;
    record_synth_cursor(to_x, to_y);
    Ok(())
}

pub(super) fn libei_type_text(req: Request<'_>, text: &str) -> anyhow::Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    let baseline = passed(req);
    libei::type_text_counted(req, text).map(|presses| expect_presses(req, baseline, presses))
}

pub(super) fn libei_press_key(req: Request<'_>, key: &str) -> anyhow::Result<()> {
    let keycode = key_to_evdev(key)
        .ok_or_else(|| anyhow::anyhow!("no evdev keycode mapping for key '{key}' (libei path)"))?;
    let baseline = passed(req);
    libei::Input::Keys(vec![
        libei::KeyTransition::Press(keycode),
        libei::KeyTransition::Release(keycode),
    ])
    .send(req)
    .inspect(|()| expect_presses(req, baseline, 1))
}

fn libei_hotkey_transitions(
    mods: &[Modifier],
    key: &str,
) -> anyhow::Result<(Vec<libei::KeyTransition>, u64)> {
    use libei::KeyTransition::{Press, Release};

    let code = key_to_evdev(key)
        .ok_or_else(|| anyhow::anyhow!("no evdev keycode mapping for key '{key}' (libei path)"))?;
    let transitions: Vec<_> = chord(mods, code)
        .into_iter()
        .map(|key| {
            if key.pressed {
                Press(key.code)
            } else {
                Release(key.code)
            }
        })
        .collect();
    let presses = transitions.len() as u64 / 2;
    Ok((transitions, presses))
}

pub(super) fn libei_hotkey(req: Request<'_>, mods: &[Modifier], key: &str) -> anyhow::Result<()> {
    let (transitions, presses) = libei_hotkey_transitions(mods, key)?;
    let baseline = passed(req);
    libei::Input::Keys(transitions)
        .send(req)
        .inspect(|()| expect_presses(req, baseline, presses))
}

#[cfg(test)]
mod tests {
    use super::super::text_keys::partition_modifiers;
    use super::*;

    mod libei_adapters {
        use super::super::*;
        use libei::local_eis::{record, Emitted};

        fn motion(x: f32, y: f32) -> Emitted {
            Emitted::Motion("wide".into(), x, y)
        }

        #[test]
        fn click_adapter_does_not_clamp_or_shift_second_monitor_point() {
            let (result, events) =
                record(|| libei_click(crate::input::Request::default(), 6237, 1014, 1, 1));
            result.unwrap();
            assert_eq!(events[0], motion(6237.0, 1014.0));
            assert_eq!(events[1], motion(6237.0, 1014.0));
        }

        #[test]
        fn click_at_origin_means_output_centre_not_literal_origin() {
            use crate::wayland::pointer::tests::vptr_output_mode_tests::{serve, OutputSpec};
            let (client, server) = std::os::unix::net::UnixStream::pair().unwrap();
            let output = OutputSpec {
                name: "DP-1",
                transform: 1,
                modes: vec![(1, 2160, 3840), (0, 640, 480)],
            };
            let compositor = std::thread::spawn(move || serve(server, vec![output], vec![]));
            let (result, events) = record(|| {
                libei_click_with(crate::input::Request::default(), 0, 0, 1, 1, || {
                    first_output_centre(Connection::from_socket(client)?)
                })
            });
            compositor.join().unwrap();
            result.unwrap();
            assert!(!events.contains(&motion(0.0, 0.0)));
            assert_eq!(events.first(), Some(&motion(1920.0, 1080.0)));
            let buttons: Vec<bool> = events
                .iter()
                .filter_map(|e| match e {
                    Emitted::Button(_, down) => Some(*down),
                    _ => None,
                })
                .collect();
            assert_eq!(buttons, vec![true, false]);
        }

        #[test]
        fn desktop_click_adapter_keeps_literal_origin() {
            let (result, events) =
                record(|| libei_click_point(crate::input::Request::default(), 0, 0, 1, 1));
            result.unwrap();
            assert_eq!(events[0], motion(0.0, 0.0));
            assert_eq!(events[1], motion(0.0, 0.0));
        }

        #[test]
        fn an_unaddressable_centre_is_refused_before_any_button_event() {
            let (result, events) = record(|| {
                libei_click_with(crate::input::Request::default(), 0, 0, 1, 1, || {
                    Ok((-960, 420))
                })
            });
            assert!(result.unwrap_err().to_string().contains("(-960, 420)"));
            assert!(events.is_empty());
        }

        #[test]
        fn move_adapter_keeps_second_monitor_point_and_literal_origin() {
            let (result, events) =
                record(|| libei_move_absolute(crate::input::Request::default(), 6237, 1014));
            result.unwrap();
            assert_eq!(events, vec![motion(6237.0, 1014.0)]);
            let (result, events) =
                record(|| libei_move_absolute(crate::input::Request::default(), 0, 0));
            result.unwrap();
            assert_eq!(events, vec![motion(0.0, 0.0)]);
        }

        #[test]
        fn drag_adapter_keeps_endpoints_and_literal_origin() {
            let (result, events) = record(|| {
                libei_drag(
                    crate::input::Request::default(),
                    &[(0, 0), (6237, 1014)],
                    2,
                    0,
                    1,
                )
            });
            result.unwrap();
            assert_eq!(events.first(), Some(&motion(0.0, 0.0)));
            assert_eq!(events[events.len() - 2], motion(6237.0, 1014.0));
        }

        #[test]
        fn positioned_scroll_scrolls_after_a_valid_move() {
            let (result, events) = record(|| {
                libei_move_absolute(crate::input::Request::default(), 6237, 1014)?;
                libei_scroll(crate::input::Request::default(), "down", 1)
            });
            result.unwrap();
            assert_eq!(
                events,
                vec![motion(6237.0, 1014.0), Emitted::Scroll(0.0, 10.0)]
            );
        }

        #[test]
        fn positioned_scroll_to_an_invalid_point_emits_no_scroll() {
            let (result, events) = record(|| {
                libei_move_absolute(crate::input::Request::default(), 8000, 100)?;
                libei_scroll(crate::input::Request::default(), "down", 1)
            });
            assert_eq!(
                result.unwrap_err().to_string(),
                "libei: (8000, 100) lies outside every announced pointer region"
            );
            assert_eq!(events, vec![]);
        }
    }

    #[test]
    fn libei_hotkey_deduplicates_modifiers_and_excludes_final_keycode() {
        use libei::KeyTransition::{Press, Release};

        let keys: Vec<String> = ["ctrl", "control", "c"]
            .into_iter()
            .map(String::from)
            .collect();
        let (mods, key) = partition_modifiers(&keys).unwrap();
        let (transitions, presses) = libei_hotkey_transitions(&mods, &key).unwrap();
        assert_eq!(
            transitions,
            vec![Press(29), Press(46), Release(46), Release(29)]
        );
        assert_eq!(presses, 2);

        let ordered_keys: Vec<String> = [
            "ctrl", "shift", "control", "alt", "shift", "super", "meta", "c",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let (mods, key) = partition_modifiers(&ordered_keys).unwrap();
        let (transitions, presses) = libei_hotkey_transitions(&mods, &key).unwrap();
        assert_eq!(
            transitions,
            vec![
                Press(29),
                Press(42),
                Press(56),
                Press(125),
                Press(46),
                Release(46),
                Release(125),
                Release(56),
                Release(42),
                Release(29),
            ]
        );
        assert_eq!(presses, 5);

        let dup_final_mods = [Modifier::Ctrl, Modifier::Shift, Modifier::Ctrl];
        let (transitions, presses) = libei_hotkey_transitions(&dup_final_mods, "ctrl").unwrap();
        assert_eq!(
            transitions,
            vec![Press(42), Press(29), Release(29), Release(42)]
        );
        assert_eq!(presses, 2);
    }
}
