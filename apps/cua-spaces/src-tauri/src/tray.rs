// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The menu bar item: a monochrome template image of the Cua Spaces mark,
//! the Cua logo in three stacked rounded squares (it follows light/dark and
//! the highlight), like other menu bar apps.
//!
//! A left click opens the main window (shows and focuses it). A right click
//! (or control-click) shows a small native menu: the app core's
//! (`window::menu`: a status line with the Spaces the user can open and
//! Cua Volume's sync state, Cua Volume's conflicts when there are any, Open
//! Cua Spaces, New Space…, Settings… and Quit), the same menu the SwiftUI
//! app's menu bar extra draws. The notch panel computes the items from the
//! same roster its tab counts (`tray_set_menu`), so both say the same
//! number. Nothing here opens the notch panel.
//!
//! Locking: Tauri's menu and tray calls run on the main thread and block
//! the caller until they are done, and the main thread takes these locks
//! too. So no lock here is ever held across a Tauri call: a handle is
//! cloned out (or swapped in) under the lock and used after its release.

use std::sync::{mpsc, Mutex, PoisonError};

use cua_spaces_app_core::window::{self as core_menu, MenuItemId};
use tauri::image::Image;
use tauri::menu::{MenuBuilder, MenuItem, MenuItemBuilder, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, Wry};

use crate::viewer_windows;

/// The tray's id (one tray per app).
pub const TRAY_ID: &str = "cua-spaces";

/// 36 x 36 px (18 pt @2x) black-on-transparent Cua Spaces mark, used as a
/// template (source: icons/tray-template.svg, scripts/icons/gen-icon-svgs.py).
const TRAY_ICON_2X: &[u8] = include_bytes!("../icons/tray-template@2x.png");

/// Menu item ids (one per core [`MenuItemId`]).
pub mod ids {
    pub const STATUS: &str = "tray-status";
    pub const OPEN: &str = "tray-open";
    pub const NEW_SPACE: &str = "tray-new-space";
    pub const SETTINGS: &str = "tray-settings";
    pub const QUIT: &str = "tray-quit";
    pub const VOLUME_CONFLICTS: &str = "tray-volume-conflicts";
}

/// What a menu item does, by id; `None` for the (disabled) status line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    OpenMain,
    NewSpace,
    Settings,
    /// The main window on the Volume page (Cua Volume's conflicts).
    Volume,
    Quit,
}

pub fn action_for(id: &str) -> Option<TrayAction> {
    match id {
        ids::OPEN => Some(TrayAction::OpenMain),
        ids::NEW_SPACE => Some(TrayAction::NewSpace),
        ids::SETTINGS => Some(TrayAction::Settings),
        ids::VOLUME_CONFLICTS => Some(TrayAction::Volume),
        ids::QUIT => Some(TrayAction::Quit),
        _ => None,
    }
}

/// Whether a tray event is the plain click that opens the main window.
pub fn opens_main(event: &TrayIconEvent) -> bool {
    matches!(
        event,
        TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        }
    )
}

/// The status line, e.g. "3 Spaces" / "No Spaces" (the app core's words).
pub fn status_text(spaces: usize) -> String {
    cua_spaces_app_core::spaces::status_line(spaces as u32)
}

/// The menu item id for a core item (`None` for a separator).
pub fn id_for(item: MenuItemId) -> Option<&'static str> {
    match item {
        MenuItemId::Status => Some(ids::STATUS),
        MenuItemId::Open => Some(ids::OPEN),
        MenuItemId::NewSpace => Some(ids::NEW_SPACE),
        MenuItemId::Settings => Some(ids::SETTINGS),
        MenuItemId::Quit => Some(ids::QUIT),
        MenuItemId::VolumeConflicts => Some(ids::VOLUME_CONFLICTS),
        MenuItemId::Separator => None,
    }
}

/// A core shortcut (`⌘,`) as a Tauri accelerator (`CmdOrCtrl+,`).
pub fn accelerator(shortcut: &str) -> Option<String> {
    let key = shortcut.strip_prefix('\u{2318}')?;
    (!key.is_empty()).then(|| format!("CmdOrCtrl+{key}"))
}

/// Keeps the status line so `list_spaces` can set it before the notch
/// panel first reports the core's menu.
pub struct TrayStatus(pub Mutex<Option<MenuItem<Wry>>>);

/// The menu, kept so captures can show it as a context menu, and the core
/// items it was built from.
pub struct TrayMenu(pub Mutex<(tauri::menu::Menu<Wry>, Vec<core_menu::MenuItem>)>);

impl TrayMenu {
    /// The menu as it is now.
    pub fn menu(&self) -> Option<tauri::menu::Menu<Wry>> {
        self.0.lock().ok().map(|m| m.0.clone())
    }
}

/// Calls `apply` with the item in `slot`, if any, after releasing the lock.
fn with_item<T: Clone>(slot: &Mutex<Option<T>>, apply: impl FnOnce(&T)) {
    let item = slot.lock().unwrap_or_else(PoisonError::into_inner).clone();
    if let Some(item) = item {
        apply(&item);
    }
}

/// Empties `slot`; the item is dropped after the lock is released.
fn clear_item<T>(slot: &Mutex<Option<T>>) {
    let item = slot.lock().unwrap_or_else(PoisonError::into_inner).take();
    drop(item);
}

/// Replaces the menu in `current` with what `show` returns for `items`,
/// unless it already shows them. `show` runs, and the old menu is dropped,
/// without the lock. `false` when nothing changed; a failed `show` keeps the
/// current menu.
fn replace_menu<M, I: PartialEq>(
    current: &Mutex<(M, Vec<I>)>,
    items: Vec<I>,
    show: impl FnOnce(&[I]) -> Result<M, String>,
) -> Result<bool, String> {
    let unchanged = current.lock().map_err(|e| e.to_string())?.1 == items;
    if unchanged {
        return Ok(false);
    }
    let menu = show(&items)?;
    let old = {
        let mut current = current.lock().map_err(|e| e.to_string())?;
        std::mem::replace(&mut *current, (menu, items))
    };
    drop(old);
    Ok(true)
}

/// The template icon, decoded.
pub fn icon() -> tauri::Result<Image<'static>> {
    Image::from_bytes(TRAY_ICON_2X)
}

pub fn run_action(app: &AppHandle, action: TrayAction) {
    let result = match action {
        TrayAction::OpenMain => viewer_windows::show_main_window(app, None),
        TrayAction::NewSpace => viewer_windows::open_new_space(app.clone()),
        TrayAction::Settings => viewer_windows::open_main_settings(app.clone()),
        TrayAction::Volume => viewer_windows::open_main_volume(app.clone()),
        TrayAction::Quit => {
            app.exit(0);
            Ok(())
        }
    };
    if let Err(error) = result {
        eprintln!("[cua-spaces] menu bar action {action:?} failed: {error}");
    }
}

/// The native menu for the core's items, and its first status line.
fn build_menu(
    app: &AppHandle,
    items: &[core_menu::MenuItem],
) -> tauri::Result<(tauri::menu::Menu<Wry>, Option<MenuItem<Wry>>)> {
    let mut builder = MenuBuilder::new(app);
    let mut status = None;
    for (i, item) in items.iter().enumerate() {
        let Some(id) = id_for(item.id) else {
            builder = builder.item(&PredefinedMenuItem::separator(app)?);
            continue;
        };
        // Item ids are unique per menu: a second status line gets its own.
        let id = if item.id == MenuItemId::Status && status.is_some() {
            format!("{id}-{i}")
        } else {
            id.to_string()
        };
        let mut b = MenuItemBuilder::with_id(id, &item.label).enabled(item.enabled);
        if let Some(acc) = item.shortcut.as_deref().and_then(accelerator) {
            b = b.accelerator(acc);
        }
        let built = b.build(app)?;
        builder = builder.item(&built);
        if item.id == MenuItemId::Status && status.is_none() {
            status = Some(built);
        }
    }
    Ok((builder.build()?, status))
}

/// Install the menu bar item.
pub fn install(app: &AppHandle) -> tauri::Result<TrayIcon> {
    let items = core_menu::menu_bar(0);
    let (menu, status) = build_menu(app, &items)?;
    app.manage(TrayStatus(Mutex::new(status)));
    app.manage(TrayMenu(Mutex::new((menu.clone(), items))));
    TrayIconBuilder::with_id(TRAY_ID)
        .icon(icon()?)
        .icon_as_template(true)
        .tooltip("Cua Spaces")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_tray_icon_event(|tray, event| {
            if opens_main(&event) {
                run_action(tray.app_handle(), TrayAction::OpenMain);
            }
        })
        .on_menu_event(|app, event| {
            if let Some(action) = action_for(event.id().as_ref()) {
                run_action(app, action);
            }
        })
        .build(app)
}

/// The status line before the notch panel first reports the core's menu
/// (registry rows only). Once it has, the core's count stands.
pub fn set_space_count(app: &AppHandle, spaces: usize) {
    let Some(status) = app.try_state::<TrayStatus>() else {
        return;
    };
    with_item(&status.0, |item| {
        let _ = item.set_text(status_text(spaces));
    });
}

/// Shows the core's menu (`window::menu` of the notch's roster); rebuilt
/// only when the items changed. Runs on the main thread, whichever thread
/// calls it, so updates happen one at a time without a lock held across them.
pub fn set_menu(app: &AppHandle, items: Vec<core_menu::MenuItem>) -> Result<(), String> {
    let (done, result) = mpsc::channel();
    let handle = app.clone();
    // On the main thread this runs the closure before it returns.
    app.run_on_main_thread(move || {
        let _ = done.send(set_menu_on_main(&handle, items));
    })
    .map_err(|e| e.to_string())?;
    result.recv().map_err(|e| e.to_string())?
}

fn set_menu_on_main(app: &AppHandle, items: Vec<core_menu::MenuItem>) -> Result<(), String> {
    let state = app
        .try_state::<TrayMenu>()
        .ok_or("the menu bar item is not installed")?;
    let changed = replace_menu(&state.0, items, |items| {
        let (menu, _) = build_menu(app, items).map_err(|e| e.to_string())?;
        let tray = app
            .tray_by_id(TRAY_ID)
            .ok_or("the menu bar item is missing")?;
        tray.set_menu(Some(menu.clone()))
            .map_err(|e| e.to_string())?;
        Ok(menu)
    })?;
    // The core's count stands from now on: registry refreshes leave it.
    if changed {
        if let Some(status) = app.try_state::<TrayStatus>() {
            clear_item(&status.0);
        }
    }
    Ok(())
}

/// The notch panel's menu for the menu bar item: the core's items for its
/// roster and Cua Volume's sync (`window.menu`).
#[tauri::command]
pub fn tray_set_menu(app: AppHandle, items: Vec<core_menu::MenuItem>) -> Result<(), String> {
    set_menu(&app, items)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Duration;

    /// Stands for a menu or item; dropping it checks that the lock is free.
    struct Probe(std::sync::Weak<Mutex<(Option<Probe>, Vec<u32>)>>);

    impl Drop for Probe {
        fn drop(&mut self) {
            if let Some(slot) = self.0.upgrade() {
                assert!(slot.try_lock().is_ok(), "dropped under the lock");
            }
        }
    }

    /// The startup deadlock: a worker sets the status text, which waits for
    /// the main thread, while the main thread clears the status in
    /// `set_menu`.
    #[test]
    fn setting_the_status_does_not_block_a_main_thread_that_needs_the_lock() {
        let slot = Arc::new(Mutex::new(Some(7)));
        let (to_main, main_queue) = mpsc::channel::<mpsc::Sender<()>>();
        let main_slot = slot.clone();
        let main = std::thread::spawn(move || {
            let reply = main_queue.recv().unwrap();
            // Bounded, so a regression fails here and does not hang.
            for _ in 0..200 {
                if let Ok(mut item) = main_slot.try_lock() {
                    *item = None;
                    drop(item);
                    let _ = reply.send(());
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let mut applied = false;
        with_item(&slot, |item| {
            assert_eq!(*item, 7);
            let (reply, done) = mpsc::channel();
            to_main.send(reply).unwrap();
            applied = done.recv_timeout(Duration::from_secs(5)).is_ok();
        });
        main.join().unwrap();
        assert!(applied, "the main thread could not take the status lock");
        assert!(slot.lock().unwrap().is_none());
        with_item(&slot, |_| panic!("there is no item any more"));
    }

    #[test]
    fn the_status_is_dropped_after_its_lock_is_released() {
        struct Item(std::sync::Weak<Mutex<Option<Item>>>, Arc<Mutex<bool>>);
        impl Drop for Item {
            fn drop(&mut self) {
                let slot = self.0.upgrade().unwrap();
                *self.1.lock().unwrap() = slot.try_lock().is_ok();
            }
        }
        let free = Arc::new(Mutex::new(false));
        let slot = Arc::new(Mutex::new(None));
        *slot.lock().unwrap() = Some(Item(Arc::downgrade(&slot), free.clone()));
        clear_item(&slot);
        assert!(*free.lock().unwrap());
        assert!(slot.lock().unwrap().is_none());
    }

    #[test]
    fn the_menu_is_shown_and_the_old_one_dropped_without_the_lock() {
        let slot = Arc::new(Mutex::new((None, vec![1])));
        slot.lock().unwrap().0 = Some(Probe(Arc::downgrade(&slot)));
        let changed = replace_menu(&slot, vec![1, 2], |items| {
            assert_eq!(items, [1, 2]);
            assert!(slot.try_lock().is_ok(), "shown under the lock");
            Ok(None)
        });
        assert_eq!(changed, Ok(true));
        assert!(slot.lock().unwrap().0.is_none());
        assert_eq!(slot.lock().unwrap().1, [1, 2]);
    }

    #[test]
    fn the_same_items_or_a_failure_keep_the_current_menu() {
        let slot = Mutex::new(("old", vec![1]));
        assert_eq!(
            replace_menu(&slot, vec![1], |_| panic!("nothing changed")),
            Ok(false)
        );
        assert_eq!(
            replace_menu(&slot, vec![2], |_| Err("no tray".into())),
            Err("no tray".to_string())
        );
        assert_eq!(*slot.lock().unwrap(), ("old", vec![1]));
        assert_eq!(replace_menu(&slot, vec![2], |_| Ok("new")), Ok(true));
        assert_eq!(*slot.lock().unwrap(), ("new", vec![2]));
    }

    #[test]
    fn the_icon_is_an_18pt_template_at_2x() {
        let image = icon().expect("the tray icon decodes");
        assert_eq!((image.width(), image.height()), (36, 36));
        // A template image is black plus alpha: every pixel's colour is black.
        for px in image.rgba().as_chunks::<4>().0 {
            if px[3] > 0 {
                assert!(
                    px[0] < 16 && px[1] < 16 && px[2] < 16,
                    "non-black pixel {px:?}"
                );
            }
        }
        assert!(
            image.rgba().as_chunks::<4>().0.iter().any(|px| px[3] > 200),
            "the mark is visible"
        );
    }

    #[test]
    fn every_core_item_has_an_id_and_the_conflicts_open_the_volume_page() {
        use cua_spaces_app_core::drive_page::{DriveConflictInput, DriveSyncInput};
        let sync = DriveSyncInput {
            feed: "live".into(),
            pending_uploads: 3,
            conflicts: vec![DriveConflictInput::default(), DriveConflictInput::default()],
            ..Default::default()
        };
        let items = core_menu::menu(&core_menu::MenuInput {
            spaces: vec![],
            keyvault: None,
            sync: Some(sync),
            ..Default::default()
        });
        assert_eq!(items[0].label, "No Spaces running \u{b7} Syncing 3\u{2026}");
        assert_eq!(items[1].id, MenuItemId::VolumeConflicts);
        assert_eq!(items[1].label, "2 conflicts");
        assert!(items[1].enabled);
        assert_eq!(id_for(items[1].id), Some(ids::VOLUME_CONFLICTS));
        assert_eq!(
            action_for(id_for(items[1].id).unwrap()),
            Some(TrayAction::Volume)
        );
        for item in &items {
            assert_eq!(id_for(item.id).is_none(), item.id == MenuItemId::Separator);
        }
    }

    #[test]
    fn the_menu_is_the_core_menu() {
        let words: Vec<(Option<&str>, String, Option<String>)> = core_menu::menu_bar(2)
            .into_iter()
            .map(|m| {
                (
                    id_for(m.id),
                    m.label,
                    m.shortcut.as_deref().and_then(accelerator),
                )
            })
            .collect();
        assert_eq!(words[0], (Some(ids::STATUS), "2 Spaces".into(), None));
        assert_eq!(words[1].0, None);
        assert_eq!(
            words[3],
            (Some(ids::NEW_SPACE), "New Space\u{2026}".into(), None)
        );
        assert_eq!(
            words[4],
            (
                Some(ids::SETTINGS),
                "Settings\u{2026}".into(),
                Some("CmdOrCtrl+,".into())
            )
        );
        assert_eq!(
            words.last().unwrap(),
            &(
                Some(ids::QUIT),
                "Quit Cua Spaces".into(),
                Some("CmdOrCtrl+Q".into())
            )
        );
        for (id, _, _) in &words {
            if let Some(id) = id {
                assert!(*id == ids::STATUS || action_for(id).is_some());
            }
        }
    }
}
