// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Which toolkit draws a process, read from `/proc`: it decides which input
//! the process takes.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;

/// `pid`, then every process below it, parents first.
pub(crate) fn process_tree(pid: u32) -> Vec<u32> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for entry in fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Ok(child) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Ok(status) = fs::read_to_string(format!("/proc/{child}/status")) else {
            continue;
        };
        let parent = status
            .lines()
            .find_map(|line| line.strip_prefix("PPid:")?.trim().parse::<u32>().ok());
        if let Some(parent) = parent {
            children.entry(parent).or_default().push(child);
        }
    }
    let mut queue = VecDeque::from([pid]);
    let mut seen = HashSet::new();
    let mut tree = Vec::new();
    while let Some(current) = queue.pop_front() {
        if seen.insert(current) {
            tree.push(current);
            queue.extend(children.get(&current).into_iter().flatten());
        }
    }
    tree
}

fn cmdline_is(pid: u32, matches: fn(&[u8]) -> bool) -> bool {
    fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|raw| matches(&raw))
}

/// A Chrome or Chromium browser, or an Electron or CEF app. There, an AT-SPI
/// text insert can succeed at the bridge while the renderer never sees it.
///
/// Linux has no bundle to look into, so the sign is Chromium's multiprocess
/// fingerprint: it forks helpers with `--type=renderer`, `--type=zygote` or
/// `--type=gpu-process`, which GTK and Qt apps never do.
pub(crate) fn is_chromium_embedder(pid: u32) -> bool {
    let helper = |pid| cmdline_is(pid, crate::at_point_policy::cmdline_is_chromium_helper);
    helper(pid) || process_tree(pid).into_iter().any(helper)
}

pub(crate) fn is_webkitgtk_embedder(pid: u32) -> bool {
    process_tree(pid).into_iter().any(|pid| {
        cmdline_is(pid, |raw| {
            let cmdline = String::from_utf8_lossy(raw);
            cmdline.contains("WebKitWebProcess") || cmdline.contains("WebKitNetworkProcess")
        })
    })
}

fn is_gtk(maps: &str) -> bool {
    maps.contains("libgtk-3.so") || maps.contains("libgtk-4.so")
}

fn is_qt(maps: &str) -> bool {
    maps.contains("libQt5Gui") || maps.contains("libQt6Gui")
}

/// Toolkits known to discard synthetic (`send_event`) X11 pointer events:
/// GTK3/4 (XInput2 only), LibreOffice VCL (all plugins), Qt5/6 (xcb, XI2).
fn drops_synthetic_pointer(maps: &str) -> bool {
    is_gtk(maps) || is_qt(maps) || maps.contains("libvcl") || maps.contains("libmergedlo")
}

fn maps_are(pid: u32, matches: fn(&str) -> bool) -> bool {
    fs::read_to_string(format!("/proc/{pid}/maps")).is_ok_and(|maps| matches(&maps))
}

pub(crate) fn synthetic_pointer_is_dropped(pid: u32) -> bool {
    maps_are(pid, drops_synthetic_pointer)
}

pub(crate) fn is_gtk_process(pid: u32) -> bool {
    maps_are(pid, is_gtk)
}

pub(crate) fn is_qt_process(pid: u32) -> bool {
    maps_are(pid, is_qt)
}

#[test]
fn qt_and_vcl_drop_synthetic_wheels_like_gtk() {
    // trycua/cua#7369: Qt (XI 2.1) reads the wheel from XI2 scroll valuators
    // and ignores synthetic Button4/5.
    for maps in [
        "7f /usr/lib/libQt5Gui.so.5\n",
        "7f /usr/lib/libQt6Gui.so.6\n",
        "7f /usr/lib/libgtk-3.so.0\n",
        "7f /opt/libreoffice/program/libmergedlo.so\n",
    ] {
        assert!(drops_synthetic_pointer(maps), "{maps}");
    }
    assert!(!drops_synthetic_pointer("7f /usr/lib/libtk8.6.so\n"));
}
