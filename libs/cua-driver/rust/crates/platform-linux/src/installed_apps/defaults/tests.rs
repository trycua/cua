// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::*;
use cua_driver_core::{
    default_apps::select, CaptureFilter, ExcludedAppsPolicy, PreferredAppSource::*,
};

fn fixture() -> (tempfile::TempDir, Xdg) {
    let tmp = tempfile::tempdir().unwrap();
    let xdg = Xdg {
        config: vec![tmp.path().join("config"), tmp.path().join("system")],
        applications: vec![tmp.path().join("user/apps"), tmp.path().join("system/apps")],
        desktops: vec!["test".into()],
        locale: None,
    };
    for dir in xdg.config.iter().chain(&xdg.applications) {
        fs::create_dir_all(dir).unwrap();
    }
    (tmp, xdg)
}

fn entry(dir: &Path, id: &str, name: &str, exec: &str, extra: &str) {
    fs::write(
        dir.join(format!("{id}.desktop")),
        format!("[Desktop Entry]\nType=Application\nName={name}\nExec={exec} %U\n{extra}\n"),
    )
    .unwrap();
}

fn running(pid: u32, name: &str) -> ProcessCandidate {
    ProcessCandidate {
        pid,
        exe_name: Some(name.into()),
        comm: name.into(),
        ..Default::default()
    }
}

#[test]
fn xdg_handlers_follow_search_order_and_resolve_real_desktop_ids() {
    let (_tmp, xdg) = fixture();
    let user = &xdg.applications[0];
    let system = &xdg.applications[1];
    entry(system, "web", "Old browser", "old-web", "");
    entry(user, "web", "Custom Web", "web-launcher", "NoDisplay=true");
    entry(system, "masked", "Hidden", "masked", "Categories=Email;");
    fs::write(
        user.join("masked.desktop"),
        "[Desktop Entry]\nHidden=true\n",
    )
    .unwrap();
    fs::create_dir(system.join("folder")).unwrap();
    entry(
        &system.join("folder"),
        "mail",
        "Custom Mail",
        "mail-launcher",
        "",
    );
    entry(
        system,
        "firefox",
        "Firefox",
        "firefox",
        "Categories=WebBrowser;",
    );
    entry(system, "reader", "My reader", "read-doc", "");
    entry(system, "player", "Music player", "play", "");
    entry(system, "edit", "Custom Editor", "edit", "");
    fs::write(
        xdg.config[0].join("test-mimeapps.list"),
        "[Default Applications]\nx-scheme-handler/https=gone.desktop;web.desktop;\n",
    )
    .unwrap();
    fs::write(xdg.config[0].join("mimeapps.list"),
        "[Default Applications]\nx-scheme-handler/https=firefox.desktop;\nx-scheme-handler/mailto=masked.desktop;folder-mail.desktop;\ntext/plain=edit.desktop;").unwrap();
    fs::write(
        xdg.config[1].join("mimeapps.list"),
        "[Default Applications]\napplication/pdf=reader.desktop;\n",
    )
    .unwrap();
    fs::write(
        system.join("mimeapps.list"),
        "[Default Applications]\naudio/mpeg=player.desktop;",
    )
    .unwrap();
    let mut apps = installed(&xdg);
    match_running(&mut apps, &[running(10, "firefox")]);
    let defaults = select(&apps, &CaptureFilter::default());
    let web = defaults.browser.unwrap();
    assert_eq!(
        (web.name.as_str(), web.identifier.as_str(), web.source),
        ("Custom Web", "web", OsDefault)
    );
    let mail = defaults.mail.unwrap();
    assert_eq!(
        (mail.name.as_str(), mail.identifier.as_str(), mail.source),
        ("Custom Mail", "folder-mail", OsDefault)
    );
    assert_eq!(defaults.pdf.unwrap().identifier, "reader");
    assert_eq!(defaults.editor.unwrap().source, OsDefault);
    assert_eq!(defaults.music.unwrap().source, OsDefault);
    let filter = ExcludedAppsPolicy {
        exclude_bundle_ids: vec![
            "web.desktop".into(),
            "mail-launcher".into(),
            "My reader".into(),
        ],
        ..Default::default()
    }
    .capture_filter()
    .unwrap();
    let safe = select(&apps, &filter);
    assert_eq!(safe.browser.unwrap().identifier, "firefox");
    assert!(safe.mail.is_none() && safe.pdf.is_none());
}

#[test]
fn desktop_categories_running_instances_and_pid_exclusions() {
    let (_tmp, xdg) = fixture();
    let root = &xdg.applications[0];
    for (id, name, exe, kind) in [
        (
            "org.gnome.Terminal",
            "Terminal",
            "gnome-terminal",
            "TerminalEmulator",
        ),
        (
            "com.mitchellh.ghostty",
            "Ghostty",
            "ghostty",
            "TerminalEmulator",
        ),
        (
            "gnome-text-editor",
            "Text Editor",
            "gnome-text-editor",
            "TextEditor",
        ),
        ("cursor", "Cursor", "cursor", "IDE"),
        ("music", "Music", "rhythmbox", "AudioVideo"),
        ("spotify", "Spotify", "spotify", "Music"),
        ("talk", "Team Talk", "talk", "InstantMessaging"),
        ("ideas", "Ideas", "ideas", "NoteTaking"),
        ("a-player", "Another player", "another", "AudioVideo"),
    ] {
        entry(root, id, name, exe, &format!("Categories={kind};"));
    }
    let mut apps = installed(&xdg);
    match_running(
        &mut apps,
        &[
            running(40, "gnome-terminal"),
            running(41, "gnome-text-editor"),
            running(42, "spotify"),
            running(43, "spotify"),
            running(44, "talk"),
            ProcessCandidate {
                cmdline: b"cursor\0--type=renderer\0".to_vec(),
                is_chromium_or_electron: true,
                ..running(45, "cursor")
            },
        ],
    );
    let defaults = select(&apps, &CaptureFilter::default());
    let music = defaults.music.unwrap();
    assert_eq!((music.name.as_str(), music.source), ("Spotify", Running));
    let terminal = defaults.terminal.unwrap();
    assert_eq!(
        (terminal.name.as_str(), terminal.source),
        ("Ghostty", Installed)
    );
    let editor = defaults.editor.unwrap();
    assert_eq!((editor.name.as_str(), editor.source), ("Cursor", Installed));
    assert_eq!(defaults.chat.unwrap().source, Running);
    assert_eq!(defaults.notes.unwrap().source, Installed);
    let filter = ExcludedAppsPolicy {
        exclude_pids: vec![43],
        ..Default::default()
    }
    .capture_filter()
    .unwrap();
    let safe = select(&apps, &filter);
    assert!(safe.music.is_none());
    assert_eq!(safe.chat.unwrap().name, "Team Talk");

    let mut apps = installed(&xdg);
    match_running(
        &mut apps,
        &[
            running(50, "gnome-terminal-server"),
            running(51, "ghostty"),
            running(52, "cursor"),
        ],
    );
    let defaults = select(&apps, &CaptureFilter::default());
    assert_eq!(defaults.terminal.unwrap().source, Running);
    assert_eq!(defaults.editor.unwrap().source, Running);
    let filter = CaptureFilter {
        exclude_bundle_ids: vec!["com.mitchellh.ghostty.desktop".into(), "CURSOR".into()],
        ..Default::default()
    };
    let safe = select(&apps, &filter);
    let terminal = safe.terminal.unwrap();
    assert_eq!(
        (terminal.name.as_str(), terminal.source),
        ("Terminal", Running)
    );
    assert_eq!(safe.editor.unwrap().identifier, "gnome-text-editor");
}

#[test]
fn filtered_desktop_identity_includes_class_and_flatpak_aliases() {
    let (_tmp, xdg) = fixture();
    let root = &xdg.applications[0];
    entry(
        root,
        "custom",
        "My Editor",
        "flatpak run --command=custom-editor org.test.Editor",
        "StartupWMClass=MyEditorWindow\nCategories=TextEditor;",
    );
    fs::write(
        xdg.config[0].join("mimeapps.list"),
        "[Default Applications]\ntext/markdown=custom.desktop;",
    )
    .unwrap();
    let apps = installed(&xdg);
    assert_eq!(
        select(&apps, &CaptureFilter::default())
            .editor
            .unwrap()
            .source,
        OsDefault
    );
    for alias in ["org.test.Editor", "MyEditorWindow", "custom-editor"] {
        let filter = CaptureFilter {
            exclude_bundle_ids: vec![alias.into()],
            ..Default::default()
        };
        assert!(select(&apps, &filter).editor.is_none());
    }
}

#[test]
fn mime_cache_indicates_support_and_never_runs_a_launcher() {
    let (_tmp, xdg) = fixture();
    let root = &xdg.applications[0];
    entry(root, "reader", "Reader", "no-such-program", "");
    entry(
        root,
        "other",
        "Unlisted",
        "other",
        "NoDisplay=true\nCategories=IDE;",
    );
    fs::write(
        root.join("mimeinfo.cache"),
        "[MIME Cache]\napplication/pdf=reader.desktop;",
    )
    .unwrap();
    let apps = installed(&xdg);
    let defaults = select(&apps, &CaptureFilter::default());
    assert_eq!(defaults.pdf.unwrap().source, Installed);
    assert!(defaults.editor.is_none());
}
