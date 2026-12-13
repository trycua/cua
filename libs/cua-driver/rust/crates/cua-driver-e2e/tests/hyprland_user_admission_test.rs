// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Native Hyprland check for a user-admitted Qt 6 app (#7870, from #7867).
//!
//! Qt 6 drops background keys on the agent seats, so the driver refuses them
//! with `client_drops_background_keys`. Listing the app's executable in
//! `$XDG_CONFIG_HOME/cua-driver/hyprland-apps.txt` admits it past that quirk
//! only, and the dispatch reports `admission: "user"`. This drives that path
//! end to end: refused before the list exists, admitted after, the text
//! reaches the background app's focused field, and the user's window keeps
//! focus throughout.
//!
//! Run only in a disposable native Hyprland desktop with the production Cua
//! plugin, the exact-candidate Driver, and `python3` with PyQt6. The list is
//! written under the test daemon's isolated config dir, never the host's.
#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use cua_driver_testkit::e2e::OracleKind;
use cua_driver_testkit::observer::{DesktopObserver, NativeObserver, TargetWindow, TargetZ};
use cua_driver_testkit::{spawn_in_job, Driver, McpDriver};
use serde_json::json;

/// A Qt 6 window whose line edit holds in-app focus and mirrors its text to
/// `argv[2]` on every change, an oracle independent of the driver.
const QT6_FIELD: &str = r#"
import sys
from PyQt6 import QtWidgets
title, out = sys.argv[1], sys.argv[2]
app = QtWidgets.QApplication(sys.argv)
win = QtWidgets.QMainWindow(); win.setWindowTitle(title); win.resize(420, 160)
field = QtWidgets.QLineEdit(); win.setCentralWidget(field)
def dump(text):
    with open(out + ".tmp", "w") as f: f.write(text)
    import os; os.replace(out + ".tmp", out)
field.textChanged.connect(dump); dump("")
win.show(); field.setFocus()
sys.exit(app.exec())
"#;

const TARGET_TITLE: &str = "CuaHyprlandUserAdmission Target";
const FOREGROUND_TITLE: &str = "CuaHyprlandUserAdmission Foreground";
const TEXT: &str = "user admitted";

fn launch(driver: &mut McpDriver, title: &str, out: &Path) -> TargetWindow {
    let child = spawn_in_job(
        Command::new("python3")
            .args(["-c", QT6_FIELD, title])
            .arg(out)
            .env("QT_QPA_PLATFORM", "wayland")
            .stdout(Stdio::null())
            .stderr(Stdio::inherit()),
    )
    .expect("launch python3 with PyQt6");
    let pid = child.id();
    driver.reaper().push(child);
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        // Step 3 of #7870: list_windows lists the app.
        let windows = driver.call("list_windows", json!({"pid": pid}));
        if let Some(window) = windows.structured()["windows"].as_array().and_then(|ws| {
            ws.iter()
                .find(|w| w["pid"].as_u64() == Some(u64::from(pid)) && w["title"] == title)
        }) {
            return TargetWindow {
                pid,
                native_id: window["window_id"].as_u64().unwrap(),
            };
        }
        assert!(
            Instant::now() < deadline,
            "Qt 6 fixture {title:?} did not map: {}",
            windows.text()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The field text the app last wrote, waiting up to `timeout` for `want`.
fn field_text(out: &Path, want: &str, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        let text = std::fs::read_to_string(out).unwrap_or_default();
        if text == want || Instant::now() >= deadline {
            return text;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn type_text(driver: &mut McpDriver, target: TargetWindow) -> cua_driver_testkit::ToolResponse {
    driver.call(
        "type_text",
        json!({"pid": target.pid, "window_id": target.native_id, "text": TEXT}),
    )
}

#[test]
#[ignore = "requires disposable native Hyprland with the production plugin, PyQt6, and exact-candidate Driver"]
fn a_user_listed_qt6_app_takes_background_text_without_moving_focus() {
    assert!(std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some());
    assert_eq!(
        std::env::var("CUA_DRIVER_RS_ENABLE_WAYLAND").as_deref(),
        Ok("1")
    );
    assert_ne!(
        std::env::var("CUA_DRIVER_EXPERIMENTAL_HYPRLAND_INPUT").as_deref(),
        Ok("1"),
        "the user list applies to the production plugin protocol only"
    );
    let mut driver = McpDriver::spawn_named("hyprland-user-admission")
        .expect("exact-candidate Driver is required");
    let config: PathBuf = driver
        .state_root()
        .expect("an isolated driver state root, so the host's app list is untouched")
        .join(".config/cua-driver");
    let list = config.join("hyprland-apps.txt");
    assert!(!list.exists(), "{}", list.display());

    let dir = tempfile::tempdir().unwrap();
    let target_out = dir.path().join("target.txt");
    let foreground_out = dir.path().join("foreground.txt");
    let target = launch(&mut driver, TARGET_TITLE, &target_out);
    // Mapped second, so the compositor gives it the user's focus.
    let foreground = launch(&mut driver, FOREGROUND_TITLE, &foreground_out);
    std::thread::sleep(Duration::from_millis(500));

    let mut observer = DesktopObserver::new(NativeObserver::new(), target);
    let baseline = observer.snapshot().expect("independent Hyprland observer");
    assert_eq!(baseline.foreground, Some(foreground.native_id));
    assert!(matches!(
        baseline.target_z,
        TargetZ::BackgroundVisible | TargetZ::BackgroundOccluded
    ));

    // Step 2: with no list, the Qt 6 key quirk refuses before any key is sent.
    let (refused, delta) = observer
        .observe(&[OracleKind::Focus, OracleKind::ZOrder], || {
            type_text(&mut driver, target)
        })
        .expect("independent action observation");
    assert!(refused.is_error(), "{}", refused.raw);
    assert_eq!(
        refused.structured()["reason"],
        "client_drops_background_keys",
        "{}",
        refused.raw
    );
    assert_eq!(refused.structured()["code"], "background_unavailable");
    delta.ensure_supported().unwrap();
    assert!(delta.violations().is_empty(), "{:?}", delta.violations());
    assert_eq!(field_text(&target_out, "", Duration::from_millis(500)), "");

    // Step 3: list the app's executable (the interpreter that owns the window).
    let executable = std::fs::read_link(format!("/proc/{}/exe", target.pid)).unwrap();
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        &list,
        format!("# #7870 live check\n{}\n", executable.display()),
    )
    .unwrap();

    driver.start_behavior_recording();
    let (admitted, delta) = observer
        .observe(&[OracleKind::Focus, OracleKind::ZOrder], || {
            type_text(&mut driver, target)
        })
        .expect("independent action observation");
    // Step 4: the result says the user, not Cua, qualified the app.
    assert!(!admitted.is_error(), "{}", admitted.raw);
    assert_eq!(
        admitted.structured()["admission"],
        "user",
        "{}",
        admitted.raw
    );
    assert!(
        admitted.text().contains("not qualified by Cua"),
        "{}",
        admitted.text()
    );
    // Step 5: the user's window keeps focus.
    delta.ensure_supported().unwrap();
    assert!(delta.violations().is_empty(), "{:?}", delta.violations());
    assert_eq!(
        observer.snapshot().unwrap().foreground,
        Some(foreground.native_id)
    );

    // Step 3, readback: the background app's own field holds the text, and
    // the focused app received none of it.
    assert_eq!(
        field_text(&target_out, TEXT, Duration::from_secs(5)),
        TEXT,
        "background Qt 6 field did not receive the admitted keys"
    );
    assert_eq!(
        field_text(&foreground_out, "", Duration::from_millis(200)),
        ""
    );
}
