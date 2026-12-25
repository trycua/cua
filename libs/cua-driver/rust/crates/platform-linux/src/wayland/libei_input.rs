// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Pointer and keyboard calls that go out through libei.

use super::connection::State;
use super::kwin_gate;
use super::libei;
use super::pointer::{record_synth_cursor, PointerButton};
use super::text_keys::key_to_evdev;
use crate::input::Request;
use wayland_client::Connection;

/// Query one `wl_output`'s pixel dimensions via a short Wayland roundtrip,
/// independent of the virtual-pointer protocol. Only used by the libei click to
/// resolve its `(0, 0)` centre default; it is not the desktop layout, so it
/// must not bound coordinates. Falls back to `(1, 1)` when no output reports a mode.
fn output_dimensions() -> anyhow::Result<(u32, u32)> {
    let conn = Connection::connect_to_env()?;
    let mut queue = conn.new_event_queue::<State>();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());
    let mut state = State::default();
    queue.roundtrip(&mut state)?;
    for _ in 0..4 {
        queue.roundtrip(&mut state)?;
    }
    Ok((state.output_w.max(1), state.output_h.max(1)))
}

pub(super) fn libei_click(
    req: Request<'_>,
    x: i32,
    y: i32,
    count: u32,
    button: u8,
) -> anyhow::Result<()> {
    libei_click_with(req, x, y, count, button, output_dimensions)
}

fn libei_click_with(
    req: Request<'_>,
    x: i32,
    y: i32,
    count: u32,
    button: u8,
    dimensions: impl FnOnce() -> anyhow::Result<(u32, u32)>,
) -> anyhow::Result<()> {
    let (px, py) = if (x, y) == (0, 0) {
        let (w, h) = dimensions()?;
        ((w / 2) as i32, (h / 2) as i32)
    } else {
        (x, y)
    };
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
    let (dx, dy): (f64, f64) = match direction.to_ascii_lowercase().as_str() {
        "up" => (0.0, -10.0),
        "down" => (0.0, 10.0),
        "left" => (-10.0, 0.0),
        "right" => (10.0, 0.0),
        other => anyhow::bail!("unknown scroll direction: {other}"),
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
    (from_x, from_y): (i32, i32),
    (to_x, to_y): (i32, i32),
    steps: u32,
    duration_ms: u64,
    button: u8,
) -> anyhow::Result<()> {
    // ei_button exposes separate Press/Released states, so the libei worker can
    // hold the button across the interpolated motion — a genuine
    // press→move→release drag.
    let btn = PointerButton::from(button);
    libei::Input::Drag {
        from: (from_x as f64, from_y as f64),
        to: (to_x as f64, to_y as f64),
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
    let baseline = kwin_gate::passed_baseline(req);
    libei::type_text_counted(req, text).map(|presses| {
        kwin_gate::note_expected_key_presses(req, baseline, presses);
    })
}

pub(super) fn libei_press_key(req: Request<'_>, key: &str) -> anyhow::Result<()> {
    let keycode = key_to_evdev(key)
        .ok_or_else(|| anyhow::anyhow!("no evdev keycode mapping for key '{key}' (libei path)"))?;
    let baseline = kwin_gate::passed_baseline(req);
    libei::Input::Keys(vec![
        libei::KeyTransition::Press(keycode),
        libei::KeyTransition::Release(keycode),
    ])
    .send(req)
    .inspect(|()| {
        kwin_gate::note_expected_key_presses(req, baseline, 1);
    })
}

fn libei_hotkey_transitions(
    mods: &[String],
    key: &str,
) -> anyhow::Result<(Vec<libei::KeyTransition>, u64)> {
    use libei::KeyTransition::{Press, Release};

    let mut modifier_codes = Vec::with_capacity(mods.len());
    for modifier in mods {
        let code = match modifier.as_str() {
            "ctrl" => 29,
            "shift" => 42,
            "alt" => 56,
            "logo" => 125,
            other => anyhow::bail!("no evdev keycode mapping for modifier '{other}'"),
        };
        if !modifier_codes.contains(&code) {
            modifier_codes.push(code);
        }
    }
    let keycode = key_to_evdev(key)
        .ok_or_else(|| anyhow::anyhow!("no evdev keycode mapping for key '{key}' (libei path)"))?;
    modifier_codes.retain(|&code| code != keycode);
    let mut transitions = Vec::with_capacity(modifier_codes.len() * 2 + 2);
    transitions.extend(modifier_codes.iter().copied().map(Press));
    transitions.push(Press(keycode));
    transitions.push(Release(keycode));
    transitions.extend(modifier_codes.iter().rev().copied().map(Release));
    let presses = (modifier_codes.len() as u64).saturating_add(1);
    Ok((transitions, presses))
}

pub(super) fn libei_hotkey(req: Request<'_>, mods: &[String], key: &str) -> anyhow::Result<()> {
    let (transitions, presses) = libei_hotkey_transitions(mods, key)?;
    let baseline = kwin_gate::passed_baseline(req);
    libei::Input::Keys(transitions).send(req).inspect(|()| {
        kwin_gate::note_expected_key_presses(req, baseline, presses);
    })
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
            let (result, events) = record(|| {
                libei_click_with(crate::input::Request::default(), 0, 0, 1, 1, || {
                    Ok((3840, 2160))
                })
            });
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
                    (0, 0),
                    (6237, 1014),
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

        let dup_final_mods: Vec<String> = ["ctrl", "shift", "ctrl"]
            .into_iter()
            .map(String::from)
            .collect();
        let (transitions, presses) = libei_hotkey_transitions(&dup_final_mods, "ctrl").unwrap();
        assert_eq!(
            transitions,
            vec![Press(42), Press(29), Release(29), Release(42)]
        );
        assert_eq!(presses, 2);

        assert!(libei_hotkey_transitions(&["unknown".into()], "c").is_err());
    }
}
