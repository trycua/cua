// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `press_key`: one key or chord, posted, invoked as the command it stands
//! for, or sent through the system input queue.

use super::{
    backend::Native,
    target::{
        background_guard, bitmap_to_screen, element_in_embedded_webview,
        focus_cached_element_for_foreground, input_window, native_parent, native_target_in_window,
        position_keyboard_cursor, refuse_if_unanswered, refuse_if_window_unanswered,
        resolve_onscreen_point_with_scroll,
    },
};
use crate::foreground_error::foreground_input_error;
use crate::input::{delivery, keyboard};
use crate::uia::snapshot::RetainedElement;
use async_trait::async_trait;
use cua_driver_core::{
    action_record::{ActionTransport, ActualDelivery, EscalationKind},
    desktop_state::spawn_blocking,
    element_token::ResolvedElement,
    os_backend::{
        DeliveryOutcome, Event, FocusClick, Injection, Input, Key, NoBackground, Perform, Refusal,
    },
};

pub(crate) struct Aim {
    hwnd: u64,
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

#[async_trait]
impl Perform<Key> for Native {
    type Aim = Aim;

    async fn on_screen(&self, input: Input<Self, Key>) -> Result<DeliveryOutcome, Refusal> {
        let hwnd = crate::input::mouse::foreground_window()?;
        position_keyboard_cursor(&self.state, &input.call, hwnd, None).await;
        let Key { key, modifiers, .. } = input.action;
        let sent = spawn_blocking(move || {
            let modifiers: Vec<&str> = modifiers.iter().map(String::as_str).collect();
            keyboard::send_key_synthesized(hwnd, &key, &modifiers)
        });
        sent.await
            .map_err(Refusal::task)?
            .map_err(|error| foreground_input_error(error, hwnd))?;
        Ok(DeliveryOutcome::untargeted(
            ActionTransport::WindowsSendInput,
        ))
    }

    async fn aim(&self, input: &Input<Self, Key>) -> Result<Aim, Refusal> {
        refuse_if_unanswered(input.pid, input.window_id, element(input), "press_key").await?;
        let hwnd = input_window(input.pid, input.window_id).await?;
        let route = if input.call.delivery.is_background() {
            background_route(input, hwnd).await?
        } else {
            Route::Post
        };
        Ok(Aim { hwnd, route })
    }

    /// A pixel's focus click moves the cursor itself, and a command has no
    /// place. Otherwise place a named session's cursor so a keyboard-first
    /// session stays visible.
    async fn show(&self, input: &Input<Self, Key>, aim: &Aim) {
        if input.point.is_none() && matches!(aim.route, Route::Post | Route::PostToPage) {
            let center = element(input).map(|element| element.center);
            let center = center.map(|(x, y)| (x.into(), y.into()));
            position_keyboard_cursor(&self.state, &input.call, aim.hwnd, center).await;
        }
    }

    async fn behind(
        &self,
        input: Input<Self, Key>,
        Aim { hwnd, route }: Aim,
    ) -> Result<DeliveryOutcome, Refusal> {
        match route {
            Route::Accelerator => return invoke_accelerator(hwnd, chord(&input.action)).await,
            Route::MenuCommand => return post_menu_command(input.pid, hwnd, &input.action).await,
            Route::PostToPage => self.focus_page(&input, hwnd).await?,
            Route::Post => {}
        }
        if input.index().is_none() && input.point.is_none() {
            refuse_if_window_unanswered(hwnd, "press_key").await?;
        }
        let pid = input.pid;
        let (_, _, element) = input.element.into_parts(None);
        let Key { key, modifiers, .. } = input.action;
        let posted = spawn_blocking(move || -> Result<(), Refusal> {
            let mods: Vec<&str> = modifiers.iter().map(String::as_str).collect();
            match element.as_ref().filter(|_| route == Route::Post) {
                Some(element) => {
                    let target = native_background_key_target(element, hwnd, pid)
                        .map_err(|cause| no_exact_target(hwnd, !mods.is_empty(), cause))?;
                    keyboard::post_key_to_hwnd(target, &key, &mods)?;
                }
                None => keyboard::post_key(hwnd, &key, &mods)?,
            }
            Ok(())
        });
        posted.await.map_err(Refusal::task)??;
        let sent = DeliveryOutcome::sent(
            ActionTransport::WindowsPostMessage,
            ActualDelivery::Background,
        );
        Ok(sent.escalate(
            EscalationKind::RetryWithForegroundDelivery,
            "retry with delivery_mode:\"foreground\" once a fresh read shows that the key did \
             not land",
        ))
    }

    /// Explicit foreground key delivery always uses `SendInput`, even after a pixel
    /// focus click and regardless of `DesktopMode` (where the focus click has
    /// already restored the prior foreground window). `PostMessageW` does not update
    /// Win32 `GetKeyState`, so Electron and Tauri/WebView2 drop modifier state
    /// (such as `Ctrl+Shift`) on foreground pixel-focused chords even though the
    /// renderer control is focused.
    async fn in_front(
        &self,
        input: Input<Self, Key>,
        Aim { hwnd, .. }: Aim,
    ) -> Result<DeliveryOutcome, Refusal> {
        let delivery = input.call.delivery;
        let (index, _, element) = input.element.into_parts(None);
        let Key { key, modifiers, .. } = input.action;
        let sent = spawn_blocking(move || {
            let modifiers: Vec<&str> = modifiers.iter().map(String::as_str).collect();
            keyboard::send_key_synthesized_after_focus(hwnd, &key, &modifiers, || {
                let Some((index, element)) = index.zip(element.as_ref()) else {
                    return Ok(());
                };
                let center = Some(element.center);
                focus_cached_element_for_foreground(Some(element), hwnd, index, center)
            })
        });
        sent.await
            .map_err(Refusal::task)?
            .map_err(|error| foreground_input_error(error, hwnd))?;
        Ok(DeliveryOutcome::sent(
            ActionTransport::WindowsSendInput,
            delivery,
        ))
    }
}

impl Native {
    /// Embedded WebView keys need the renderer's actual focus target,
    /// not merely the owning top-level HWND. These hosts
    /// can activate their frame from UIA SetFocus even under
    /// WS_EX_NOACTIVATE. Their proven-safe pixel route establishes renderer
    /// focus with a posted click, so reuse that route at the AX element's
    /// cached center.
    async fn focus_page(&self, input: &Input<Self, Key>, hwnd: u64) -> Result<(), Refusal> {
        let (Some(index), Some(element)) = (input.index(), element(input)) else {
            return Ok(());
        };
        let guard = background_guard(Some(hwnd), true).await?;
        let (x, y) = resolve_onscreen_point_with_scroll(
            Some(element),
            hwnd,
            index,
            element.center,
            "press_key",
            "focusing for key delivery",
        )?;
        let (left, top) = bitmap_to_screen(hwnd, 0, 0);
        // Release the outer guard before the shared pixel helper. The click handler
        // owns a guard around the click itself, then releases it before its
        // renderer settle period. This is the exact route already proven by
        // the PX background cell, including targeted injection fallback.
        drop(guard);
        let click = FocusClick {
            pid: input.pid,
            window_id: Some(hwnd),
            point: ((x - left).into(), (y - top).into()),
            parent: &input.call,
            native: true,
        };
        click.send(self, false).await
    }
}

fn element(input: &Input<Native, Key>) -> Option<&RetainedElement> {
    match &input.element {
        ResolvedElement::Element { element, .. } => Some(element),
        ResolvedElement::None => None,
    }
}

fn chord(action: &Key) -> Vec<String> {
    let mut keys = action.modifiers.clone();
    keys.push(action.key.clone());
    keys
}

/// Classify known background drops before touching UIA focus. Focusing
/// first made an honest Chromium refusal transiently activate the target.
async fn background_route(input: &Input<Native, Key>, hwnd: u64) -> Result<Route, Refusal> {
    let has_modifiers = !input.action.modifiers.is_empty();
    let element = element(input);
    let untargeted = element.is_none() && input.point.is_none();
    // A posted chord cannot reach XAML controls. Use an advertised
    // accelerator only for background window shortcuts.
    if has_modifiers && untargeted && keyboard::is_xaml_host_hwnd(hwnd) {
        return Ok(Route::Accelerator);
    }
    let event = if has_modifiers {
        Event::KeyCombo
    } else {
        Event::Key
    };
    let dropped = px_focus_drops_background_key(input.point.is_some(), has_modifiers)
        || delivery::background_key_would_be_dropped(
            hwnd,
            event,
            has_modifiers && element.is_some(),
            element,
        )
        .await;
    if dropped {
        // A menu command applies to the entire window. Never substitute
        // it for input aimed at a control or a guessed window of the PID.
        if has_modifiers && untargeted && !input.call.desktop_scope && input.window_id == Some(hwnd)
        {
            return Ok(Route::MenuCommand);
        }
        return Err(delivery::dropped(hwnd, event));
    }
    let Some(element) = element.filter(|_| crate::input::has_chromium_descendant(hwnd)) else {
        return Ok(Route::Post);
    };
    let element = element.clone();
    let in_page = spawn_blocking(move || {
        element_in_embedded_webview(
            element.nearest_native_window_handle(),
            hwnd,
            crate::input::is_chromium_target_window,
            native_parent,
        )
    });
    Ok(if in_page.await.unwrap_or(false) {
        Route::PostToPage
    } else {
        Route::Post
    })
}

/// Pixel-focused background chords cannot update `GetKeyState` and cannot be
/// safely routed as window-level shortcuts. This does not depend on
/// `has_chromium_descendant`. Unmodified pixel-focused keystrokes still flow to
/// `would_be_silently_dropped` so native and embedded-WebView2 `px/background`
/// key taps continue working.
fn px_focus_drops_background_key(px_focus: bool, has_modifiers: bool) -> bool {
    px_focus && has_modifiers
}

async fn invoke_accelerator(hwnd: u64, keys: Vec<String>) -> Result<DeliveryOutcome, Refusal> {
    let keys = keys.join("+");
    let combo = keys.clone();
    // `try_invoke_accelerator_in_window` bounds the cross-process
    // subtree walk, so a hung provider ends in the refusal below
    // instead of blocking the daemon.
    let invoked = spawn_blocking(move || {
        crate::uia::windows_enum::try_invoke_accelerator_in_window(hwnd as isize, &combo)
    });
    match invoked.await.map_err(Refusal::task)? {
        Ok((true, _)) => Ok(DeliveryOutcome::sent(
            ActionTransport::WindowsPostMessage,
            ActualDelivery::Unknown,
        )
        .by(format!("the UIA accelerator for {keys}"))),
        Ok((false, scanned)) => {
            let cause = format!(
                "no UIA AcceleratorKey or `(Ctrl+X)`-style name hint matches `{keys}` (scanned \
                 {scanned} element(s)); the action may sit behind a closed menu"
            );
            Err(xaml_chord(hwnd, keys, cause))
        }
        Err(error) => Err(accelerator_failed(hwnd, keys, error.to_string())),
    }
}

/// Background refusal for a XAML shortcut that no UIA element could carry.
/// Posted key messages never reach these targets, so the honest answer is the
/// shared `background_unavailable` signal: the caller retries with
/// `delivery_mode:"foreground"`, which sends the chord through SendInput.
fn xaml_chord(hwnd: u64, keys: String, cause: String) -> Refusal {
    let class = delivery::read_class_name(hwnd);
    NoBackground::XamlChord { class, keys, cause }.into()
}

/// A higher-integrity target is refused as such, without the way to the
/// foreground: UIPI blocks `SendInput` too.
fn accelerator_failed(hwnd: u64, keys: String, cause: String) -> Refusal {
    if !cause.starts_with(crate::input::UIA_UIPI_BLOCKED) {
        let cause = format!("the UIA accelerator route failed: {cause}");
        return xaml_chord(hwnd, keys, cause);
    }
    NoBackground::Injection {
        class: delivery::read_class_name(hwnd),
        event: Event::KeyCombo,
        cause,
        why: Injection::Uipi,
        begun: false,
    }
    .into()
}

async fn post_menu_command(pid: u32, hwnd: u64, action: &Key) -> Result<DeliveryOutcome, Refusal> {
    let keys = chord(action);
    let posted = spawn_blocking(move || crate::input::menu_shortcut::try_post(pid, hwnd, &keys));
    posted
        .await
        .map_err(Refusal::task)?
        .ok_or_else(|| delivery::dropped(hwnd, Event::KeyCombo))?;
    let sent = DeliveryOutcome::sent(
        ActionTransport::WindowsPostMessage,
        ActualDelivery::Background,
    );
    Ok(sent.by(format!("the menu command for {}", chord(action).join("+"))))
}

/// Resolve only the admitted control's native message target. UIA SetFocus
/// is not a background preparation step: providers can activate their frame.
fn native_background_key_target(
    element: &RetainedElement,
    owner: u64,
    pid: u32,
) -> Result<u64, &'static str> {
    let target = element
        .native_window_handle()
        .ok_or("exact element has no native keyboard target")?;
    if !native_target_in_window(target, owner, pid) {
        return Err("exact element's native keyboard target is outside the admitted window");
    }
    Ok(target)
}

fn no_exact_target(hwnd: u64, has_modifiers: bool, cause: &str) -> Refusal {
    NoBackground::Injection {
        class: delivery::read_class_name(hwnd),
        event: if has_modifiers {
            Event::KeyCombo
        } else {
            Event::Key
        },
        cause: format!("{cause}; no keyboard input was sent"),
        why: Injection::Failed,
        begun: false,
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::{accelerator_failed, px_focus_drops_background_key};

    #[test]
    fn a_failed_accelerator_is_unavailable_and_a_blocked_one_says_so() {
        let blocked = format!(
            "{}: window 0x10 (pid 42) blocked",
            crate::input::UIA_UIPI_BLOCKED
        );
        for (cause, code) in [
            ("no element matches", "background_unavailable"),
            (blocked.as_str(), "background_uipi_blocked"),
        ] {
            let refusal = accelerator_failed(0, "ctrl+s".into(), cause.into());
            assert_eq!(refusal.code().as_deref(), Some(code));
        }
    }

    #[test]
    fn px_focus_refuses_background_chords_without_blocking_plain_keys() {
        assert!(!px_focus_drops_background_key(false, false));
        assert!(!px_focus_drops_background_key(false, true));
        assert!(!px_focus_drops_background_key(true, false));
        assert!(px_focus_drops_background_key(true, true));
    }
}
