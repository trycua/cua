// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `press_key`: one key or chord, posted, invoked as the command it stands
//! for, or sent through the system input queue.

use super::{
    blocking, in_front, on_desktop, posted,
    target::{bitmap_to_screen, Target, UNCONFIRMED},
    Native,
};
use crate::focus::{Front, Fronted, Purpose};
use crate::input::{
    delivery::{self, Event},
    keyboard,
};
use cua_driver_core::os::Sent;
use cua_driver_core::{
    action_record::{ActionTransport, ActualDelivery, EscalationKind},
    desktop_state::spawn_blocking,
    os::{Aimed, Attempt, DeliveryOutcome, FocusClick, FocusClickMode, Input, Key, Refusal},
};

pub(crate) struct Aim {
    target: Target,
    route: Route,
}

/// Which way a background key goes. The foreground has only one.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Route {
    /// Posted to the control or to the window's focused child.
    Post,
    /// The same, after a click gives the page the focus.
    PostToPage,
    /// The element that advertises the chord as its accelerator.
    Accelerator,
    /// The command of the window's own menu bar.
    MenuCommand,
}

type Act = Aimed<Native, Key, Aim>;

impl Native {
    pub(super) async fn send_key(&self, input: Input<Self, Key>) -> Sent {
        if input.desktop {
            return self.key_screen(input).await;
        }
        let mut act = Aimed::prepare(self, input, Self::key_aim, Self::key_show).await?;
        act.focus(self).await?;
        if let Attempt::Done(sent) = self.control_key(&mut act).await? {
            return Ok(sent);
        }
        act.deliver(self, Self::key_front, Self::bg_key, Self::fg_key)
            .await
    }

    async fn key_screen(&self, input: Input<Self, Key>) -> Result<DeliveryOutcome, Refusal> {
        let window = crate::input::mouse::foreground_window()?;
        self.show_keys(&input.call, window, None);
        let Key { key, modifiers, .. } = input.action;
        blocking(move || {
            let front = Fronted::keep(window)?;
            keyboard::send_key(&front, &key, &modifiers, || Ok(()))
        })
        .await??;
        Ok(on_desktop())
    }

    async fn key_aim(&self, input: &Input<Self, Key>) -> Result<Aim, Refusal> {
        let target = Target::of(input).await?;
        target.refuse_unready(false).await?;
        let route = if input.call.delivery.is_background() {
            background_route(input, &target).await?
        } else {
            Route::Post
        };
        Ok(Aim { target, route })
    }

    /// A pixel's focus click moves the cursor itself, and a command has no
    /// place. Otherwise place a named session's cursor so a keyboard-first
    /// session stays visible.
    async fn key_show(&self, act: &Act) {
        let Aim { target, route } = &act.aim;
        if act.input.point.is_none() && matches!(route, Route::Post | Route::PostToPage) {
            let center = target.element().map(|element| element.center);
            self.show_keys(&act.input.call, target.hwnd, center);
        }
    }

    fn key_front(&self, act: &Act) -> Option<Front> {
        act.aim.target.front(Purpose::Keys)
    }
}

impl Native {
    /// The command a background chord stands for, where the target drops the
    /// chord itself.
    async fn control_key(&self, act: &mut Act) -> Result<Attempt, Refusal> {
        let action = &act.input.action;
        let mut keys = action.modifiers.clone();
        keys.push(action.key.clone());
        let done = match act.aim.route {
            Route::Post | Route::PostToPage => return Ok(Attempt::Fallback),
            Route::Accelerator => invoke_accelerator(act.aim.target.hwnd, keys.join("+")).await?,
            Route::MenuCommand => post_menu_command(&act.aim.target, keys).await?,
        };
        Ok(Attempt::Done(done))
    }

    async fn bg_key(&self, act: Act) -> Result<DeliveryOutcome, Refusal> {
        let Aimed { input, aim } = act;
        let Aim { target, route } = aim;
        if route == Route::PostToPage {
            self.focus_page(&input, &target).await?;
        }
        if target.element.is_none() && input.point.is_none() {
            target.refuse_if_window_unanswered().await?;
        }
        let Key { key, modifiers, .. } = input.action;
        blocking(move || -> anyhow::Result<()> {
            let Some(element) = target.element().filter(|_| route == Route::Post) else {
                return keyboard::post_key(target.hwnd, &key, &modifiers);
            };
            // Only the admitted control's native message target. UIA SetFocus
            // is not a background preparation step: providers can activate
            // their frame.
            let native = element.native_window_handle();
            let native = native
                .filter(|&native| target.holds(native))
                .ok_or_else(|| {
                    Refusal::background("the element has no window of its own to post keys to")
                })?;
            keyboard::post_key_to_hwnd(native, &key, &modifiers)
        })
        .await??;
        let sent = posted();
        Ok(sent.escalate(EscalationKind::RetryWithForegroundDelivery, UNCONFIRMED))
    }

    /// `PostMessageW` does not update Win32 `GetKeyState`, so Electron and
    /// Tauri/WebView2 would drop modifier state (such as `Ctrl+Shift`) here
    /// even though the renderer control is focused.
    fn fg_key(&self, front: &Fronted, act: &Act) -> Result<DeliveryOutcome, Refusal> {
        let target = &act.aim.target;
        let Key { key, modifiers, .. } = &act.input.action;
        keyboard::send_key(front, key, modifiers, || {
            target.focus(front, target.element().map(|element| element.center))
        })?;
        Ok(in_front())
    }
}

impl Native {
    /// Embedded WebView keys need the renderer's actual focus target,
    /// not merely the owning top-level HWND. These hosts
    /// can activate their frame from UIA SetFocus even under
    /// WS_EX_NOACTIVATE. Their proven-safe pixel route establishes renderer
    /// focus with a posted click, so reuse that route at the AX element's
    /// cached center.
    async fn focus_page(&self, input: &Input<Self, Key>, target: &Target) -> Result<(), Refusal> {
        let Some(element) = target.element() else {
            return Ok(());
        };
        // The click arms its own guard and releases it before its renderer
        // settle period.
        let still = target.hold_inactive().await?;
        let (x, y) = target.onscreen(element.center)?;
        drop(still);
        let (left, top) = bitmap_to_screen(target.hwnd, 0, 0);
        let click = FocusClick {
            pid: target.pid,
            window_id: Some(target.hwnd),
            point: ((x - left).into(), (y - top).into()),
            parent: &input.call,
            native: true,
        };
        click.send(self, FocusClickMode::BackgroundFocus).await
    }
}

/// Classify known background drops before touching UIA focus. Focusing
/// first made an honest Chromium refusal transiently activate the target.
async fn background_route(input: &Input<Native, Key>, target: &Target) -> Result<Route, Refusal> {
    let chord = !input.action.modifiers.is_empty();
    let (hwnd, element) = (target.hwnd, target.element());
    let untargeted = element.is_none() && input.point.is_none();
    // A posted chord cannot reach XAML controls. Use an advertised
    // accelerator only for background window shortcuts.
    if chord && untargeted && keyboard::is_xaml_host_hwnd(hwnd) {
        return Ok(Route::Accelerator);
    }
    let event = if chord { Event::KeyCombo } else { Event::Key };
    // A chord after a focus click can't update `GetKeyState`, and can't be
    // routed as a window-level shortcut either.
    let dropped = (input.point.is_some() && chord)
        || delivery::background_key_would_be_dropped(
            hwnd,
            event,
            chord && element.is_some(),
            element,
        )
        .await;
    if dropped {
        // A menu command applies to the entire window. Never substitute
        // it for input aimed at a control or a guessed window of the PID.
        if chord && untargeted && !input.call.desktop_scope && input.window_id.is_some() {
            return Ok(Route::MenuCommand);
        }
        return Err(delivery::dropped(hwnd, event));
    }
    let Some(element) = element.filter(|_| crate::input::has_chromium_descendant(hwnd)) else {
        return Ok(Route::Post);
    };
    let (target, element) = (target.clone(), element.clone());
    let in_page = move || target.in_embedded_webview(element.nearest_native_window_handle());
    Ok(if spawn_blocking(in_page).await.unwrap_or(false) {
        Route::PostToPage
    } else {
        Route::Post
    })
}

async fn invoke_accelerator(hwnd: u64, keys: String) -> Result<DeliveryOutcome, Refusal> {
    let combo = keys.clone();
    // It bounds the cross-process subtree walk, so a hung provider ends in a
    // refusal instead of blocking the daemon.
    let invoked = blocking(move || {
        crate::uia::windows_enum::try_invoke_accelerator_in_window(hwnd as isize, &combo)
    });
    let invoked = invoked.await?;
    match invoked.map_err(delivery::undelivered)? {
        (true, _) => {
            let route = ActionTransport::WindowsPostMessage;
            let done = DeliveryOutcome::sent(route, ActualDelivery::Unknown);
            Ok(done.by(format!("the UIA accelerator for {keys}")))
        }
        (false, scanned) => Err(Refusal::background(format!(
            "none of {scanned} UIA elements names {keys} as its accelerator, and this XAML window \
             ignores posted keys"
        ))),
    }
}

async fn post_menu_command(target: &Target, keys: Vec<String>) -> Result<DeliveryOutcome, Refusal> {
    let (pid, hwnd, name) = (target.pid, target.hwnd, keys.join("+"));
    blocking(move || crate::input::menu_shortcut::try_post(pid, hwnd, &keys))
        .await?
        .ok_or_else(|| delivery::dropped(hwnd, Event::KeyCombo))?;
    let sent = posted();
    Ok(sent.by(format!("the menu command for {name}")))
}
