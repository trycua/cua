// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Resolve a classic Win32 menu shortcut without posting any key messages.
//! The only command source is the requested window's live menu bar.

use crate::win32::windows::window_owner_pid;
use cua_driver_core::desktop_state::Dispatch;
use std::mem::size_of;
use windows::core::PWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
use windows::Win32::UI::WindowsAndMessaging::*;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Shortcut {
    key: u16,
    shift: bool,
}

impl Shortcut {
    fn parse<'a>(mut parts: impl DoubleEndedIterator<Item = &'a str>) -> Option<Self> {
        let key = crate::keycodes::ascii_alphanumeric_virtual_key_code(parts.next_back()?)?;
        let (mut ctrl, mut shift) = (false, false);
        for part in parts {
            if !ctrl && (part.eq_ignore_ascii_case("ctrl") || part.eq_ignore_ascii_case("control"))
            {
                ctrl = true;
            } else if !shift && part.eq_ignore_ascii_case("shift") {
                shift = true;
            } else {
                return None;
            }
        }
        ctrl.then_some(Self { key, shift })
    }

    fn advertised_by(self, text: &str) -> bool {
        let Some((label, suffix)) = text.split_once('\t') else {
            return false;
        };
        !label.trim().is_empty()
            && Self::parse(suffix.split('+').map(|s| s.trim_matches(' '))) == Some(self)
    }
}

#[derive(PartialEq, Eq)]
struct Command {
    id: u16,
    label: String,
    popups: Vec<(u32, HMENU)>,
}

struct Search {
    shortcut: Shortcut,
    require_enabled: bool,
    remaining: u32,
    ids: Vec<u16>,
    command: Option<Command>,
}

impl Search {
    fn resolve(menu: HMENU, shortcut: Shortcut, require_enabled: bool) -> Option<Command> {
        let mut search = Self {
            shortcut,
            require_enabled,
            remaining: 512,
            ids: Vec::new(),
            command: None,
        };
        search.visit(menu, true, &mut Vec::new())?;
        let command = search.command?;
        // WM_COMMAND carries only the low word. A second use of that ID,
        // even under a different label, makes the dispatch ambiguous.
        (search
            .ids
            .iter()
            .filter(|&&other| command.id == other)
            .count()
            == 1)
            .then_some(command)
    }

    fn visit(&mut self, menu: HMENU, enabled: bool, path: &mut Vec<(u32, HMENU)>) -> Option<()> {
        let mut info = MENUINFO {
            cbSize: size_of::<MENUINFO>() as u32,
            fMask: MIM_STYLE,
            ..Default::default()
        };
        unsafe { GetMenuInfo(menu, &mut info) }.ok()?;
        if path.len() >= 8 || info.dwStyle.contains(MNS_NOTIFYBYPOS) {
            return None;
        }
        let count = u32::try_from(unsafe { GetMenuItemCount(Some(menu)) }).ok()?;
        self.remaining = self.remaining.checked_sub(count)?;
        for pos in 0..count {
            let mut text = [0u16; 512];
            let mut item = MENUITEMINFOW {
                cbSize: size_of::<MENUITEMINFOW>() as u32,
                fMask: MIIM_STRING | MIIM_ID | MIIM_SUBMENU | MIIM_STATE | MIIM_FTYPE,
                dwTypeData: PWSTR(text.as_mut_ptr()),
                cch: text.len() as u32,
                ..Default::default()
            };
            unsafe { GetMenuItemInfoW(menu, pos, true, &mut item) }.ok()?;
            if item.fType.contains(MFT_SEPARATOR) {
                continue;
            }
            // An opaque or truncated label could hide another match.
            if item.fType.0 & (MFT_OWNERDRAW | MFT_BITMAP).0 != 0
                || item.cch as usize >= text.len() - 1
            {
                return None;
            }
            let enabled = enabled && item.fState.0 & MFS_DISABLED.0 == 0;
            if !item.hSubMenu.0.is_null() {
                path.push((pos, item.hSubMenu));
                self.visit(item.hSubMenu, enabled, path)?;
                path.pop();
                continue;
            }
            self.ids.push(item.wID as u16);
            let label = String::from_utf16(&text[..item.cch as usize]).ok()?;
            if self.shortcut.advertised_by(&label) {
                if (self.require_enabled && !enabled)
                    || self.command.is_some()
                    || !(1..0xf000).contains(&item.wID)
                {
                    return None;
                }
                self.command = Some(Command {
                    id: item.wID as u16,
                    label,
                    popups: path.clone(),
                });
            }
        }
        Some(())
    }
}

fn window_menu(pid: u32, hwnd: HWND) -> Option<HMENU> {
    if window_owner_pid(hwnd.0 as u64) != Some(pid)
        || unsafe { GetAncestor(hwnd, GA_ROOT) } != hwnd
        || !unsafe { IsWindowVisible(hwnd) }.as_bool()
        || !unsafe { IsWindowEnabled(hwnd) }.as_bool()
        || unsafe { IsIconic(hwnd) }.as_bool()
    {
        return None;
    }
    let menu = unsafe { GetMenu(hwnd) };
    (!menu.0.is_null()).then_some(menu)
}

/// Let the app update disabled items as it does for a translated shortcut.
/// Only notify the matching path. Each of at most eight sends is bounded.
fn refresh(pid: u32, hwnd: HWND, bar: HMENU, command: &Command) -> Option<()> {
    let notify = |msg, menu: HMENU, position| {
        Dispatch::current().check().ok()?;
        let result = unsafe {
            SendMessageTimeoutW(
                hwnd,
                msg,
                WPARAM(menu.0 as usize),
                LPARAM(position),
                SMTO_ABORTIFHUNG | SMTO_ERRORONEXIT,
                200,
                None,
            )
        };
        (result.0 != 0).then_some(())
    };
    if window_menu(pid, hwnd)? != bar {
        return None;
    }
    notify(WM_INITMENU, bar, 0)?;
    let mut parent = bar;
    for &(position, popup) in &command.popups {
        if window_menu(pid, hwnd)? != bar || unsafe { GetSubMenu(parent, position as i32) } != popup
        {
            return None;
        }
        notify(WM_INITMENUPOPUP, popup, position as isize)?;
        parent = popup;
    }
    Some(())
}

pub(crate) fn try_post(pid: u32, hwnd: u64, keys: &[String]) -> Option<()> {
    let shortcut = Shortcut::parse(keys.iter().map(String::as_str))?;
    let target = HWND(hwnd as *mut _);
    let menu = window_menu(pid, target)?;
    if crate::hybrid_chromium::chromium_blocks_menu_shortcut(
        super::is_chromium_target_window(hwnd),
        || super::has_chromium_descendant(hwnd),
        || super::keyboard::probe_hybrid_focus(hwnd),
    ) || super::has_xaml_descendant_window(hwnd)
        || super::delivery::is_wpf_target_window(hwnd)
        || super::delivery::is_tk_target_window(hwnd)
        || super::delivery::is_gtk_target_window(hwnd)
        || super::delivery::is_vcl_target_window(hwnd)
        || super::delivery::is_winui3_target_window(hwnd)
        || super::post_message_blocked_by_uipi(hwnd).is_some()
    {
        return None;
    }
    // An app can leave an available command grayed until its popup handler
    // runs, so the enabled state only counts after the refresh.
    let command = Search::resolve(menu, shortcut, false)?;
    refresh(pid, target, menu, &command)?;
    // A handler can disable, replace or duplicate the binding. Require the
    // same unique, enabled command on the same live bar after all callbacks.
    if Search::resolve(menu, shortcut, true)? != command || window_menu(pid, target)? != menu {
        return None;
    }
    // The request may have ended while the target processed a menu callback.
    Dispatch::current().admit().ok()?;
    unsafe {
        PostMessageW(
            Some(target),
            WM_COMMAND,
            WPARAM(command.id.into()),
            LPARAM(0),
        )
    }
    .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::w;

    #[test]
    fn only_a_literal_ctrl_chord_matches_the_tab_suffix() {
        let shortcut = Shortcut::parse(["SHIFT", "Control", "1"].into_iter()).unwrap();
        assert!(shortcut.advertised_by("&View\tCtrl+Shift+1"));
        assert!(shortcut.advertised_by("表示\tShift + Ctrl + 1"));
        for label in [
            "Ctrl+Shift+1",
            "View (Ctrl+Shift+1)",
            "View\tCtrl+1",
            "View\tCtrl+Shift+1, Ctrl+2",
            "View\tCtrl+Shift+1\tCtrl+2",
        ] {
            assert!(!shortcut.advertised_by(label), "{label}");
        }
        for keys in [
            "alt+n",
            "ctrl+alt+s",
            "ctrl+s+d",
            "s+ctrl",
            "ctrl+ctrl+s",
            "ctrl+f1",
        ] {
            assert!(Shortcut::parse(keys.split('+')).is_none(), "{keys}");
        }
    }

    #[test]
    fn command_id_must_be_unambiguous_in_the_low_word() {
        let shortcut = Shortcut::parse(["ctrl", "s"].into_iter()).unwrap();
        unsafe {
            let menu = CreatePopupMenu().unwrap();
            AppendMenuW(menu, MF_STRING, 42, w!("Save\tCtrl+S")).unwrap();
            assert_eq!(Search::resolve(menu, shortcut, true).unwrap().id, 42);
            AppendMenuW(menu, MF_STRING, 0x1002a, w!("Other")).unwrap();
            assert!(Search::resolve(menu, shortcut, true).is_none());
            DestroyMenu(menu).unwrap();
        }
    }

    #[test]
    fn a_disabled_match_is_located_but_not_accepted_until_enabled() {
        let shortcut = Shortcut::parse(["ctrl", "c"].into_iter()).unwrap();
        unsafe {
            let bar = CreateMenu().unwrap();
            let edit = CreatePopupMenu().unwrap();
            AppendMenuW(edit, MF_GRAYED, 42, w!("&Copy\tCtrl+C")).unwrap();
            AppendMenuW(bar, MF_POPUP, edit.0 as usize, w!("&Edit")).unwrap();
            let located = Search::resolve(bar, shortcut, false);
            assert!(located.is_some());
            assert!(Search::resolve(bar, shortcut, true).is_none());

            let _ = EnableMenuItem(edit, 42, MF_BYCOMMAND | MF_ENABLED);
            assert!(Search::resolve(bar, shortcut, true) == located);

            let _ = EnableMenuItem(bar, 0, MF_BYPOSITION | MF_GRAYED);
            assert!(Search::resolve(bar, shortcut, false) == located);
            assert!(Search::resolve(bar, shortcut, true).is_none());

            AppendMenuW(edit, MF_GRAYED, 43, w!("Copy all\tCtrl+C")).unwrap();
            assert!(Search::resolve(bar, shortcut, false).is_none());
            DestroyMenu(bar).unwrap();
        }
    }

    #[test]
    fn owner_drawn_and_position_based_menus_cannot_use_wm_command() {
        let shortcut = Shortcut::parse(["ctrl", "s"].into_iter()).unwrap();
        unsafe {
            let menu = CreatePopupMenu().unwrap();
            AppendMenuW(menu, MF_STRING, 42, w!("Save\tCtrl+S")).unwrap();
            let info = MENUINFO {
                cbSize: size_of::<MENUINFO>() as u32,
                fMask: MIM_STYLE,
                dwStyle: MNS_NOTIFYBYPOS,
                ..Default::default()
            };
            SetMenuInfo(menu, &info).unwrap();
            assert!(Search::resolve(menu, shortcut, true).is_none());
            DestroyMenu(menu).unwrap();

            let menu = CreatePopupMenu().unwrap();
            AppendMenuW(menu, MF_STRING, 42, w!("Save\tCtrl+S")).unwrap();
            AppendMenuW(menu, MF_OWNERDRAW, 43, None).unwrap();
            assert!(Search::resolve(menu, shortcut, true).is_none());
            DestroyMenu(menu).unwrap();
        }
    }
}
