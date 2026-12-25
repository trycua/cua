// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Openbox maps a non-focusing GTK dialog below the active client, then
//! raises its transient group without a focus change. Reacting to FocusIn
//! misses the raise, and lowering the group afterwards is already too late.
//! Keep the *target* in the lower layer for the mapping interval. Never
//! change the user's window, grab input or reassert a previous selection.

use super::*;
use cua_driver_core::desktop_state::desktop;
use cua_driver_core::desktop_state::handback::{MAPPING_GUARD, RESTORE_LIMIT};

const PROMPT_REACTION: Duration = Duration::from_millis(320);

/// The WM reinserts a returning normal client just below the active
/// window. Do not cross another normal client on either transition.
fn can_change_layer(
    stack: &[Window],
    parent: Window,
    active: Window,
    mut normal: impl FnMut(Window) -> bool,
) -> bool {
    let Some((_, below_active)) = stack.split_last().filter(|(top, _)| **top == active) else {
        return false;
    };
    below_active.contains(&parent)
        && normal(parent)
        && below_active.iter().all(|&w| w == parent || !normal(w))
}

struct Layer {
    x: X,
    parent: Window,
    pid: u32,
    active: Window,
    focus: Window,
    state: u32,
    below: u32,
    above: u32,
    fullscreen: u32,
    modal: u32,
}

impl Layer {
    fn begin(pid: u32, window: u64) -> Option<Self> {
        let parent = Window::try_from(window).ok()?;
        if crate::desktop::desktop() != crate::desktop::Desktop::X11 || parent == 0 {
            return None;
        }
        let x = X::open().ok()?;
        let active = x.active_window()?;
        if active == parent
            || x.window_manager().as_deref() != Some("Openbox")
            || crate::input::targeted::synthetic_input_ignored_by(pid) != Some("GTK3")
        {
            return None;
        }
        let focus = x.core_focus().0;
        let user = x.owner_pid(active)?;
        if user == pid
            || x.window_pid(parent) != Some(pid)
            || x.owner_pid(focus) != Some(user)
            || !crate::x11::window_belongs_to_pid_on(&x.conn, window, pid)
            || x.transient_for(parent).is_some()
        {
            return None;
        }
        let atom = |name: &[u8]| {
            let id = x.conn.intern_atom(true, name).ok()?.reply().ok()?.atom;
            (id != 0).then_some(id)
        };
        let guard = Self {
            parent,
            pid,
            active,
            focus,
            state: atom(b"_NET_WM_STATE")?,
            below: atom(b"_NET_WM_STATE_BELOW")?,
            above: atom(b"_NET_WM_STATE_ABOVE")?,
            fullscreen: atom(b"_NET_WM_STATE_FULLSCREEN")?,
            modal: atom(b"_NET_WM_STATE_MODAL")?,
            x,
        };
        let stack = guard.x.client_list();
        if !can_change_layer(&stack, parent, active, |w| {
            guard.x.window_viewable(w) && guard.normal(w)
        }) || !guard.unchanged()
        {
            return None;
        }
        Some(guard)
    }

    fn normal(&self, w: Window) -> bool {
        let flags = self.x.window_property(w, self.state, 64);
        ![self.below, self.above, self.fullscreen]
            .iter()
            .any(|f| flags.contains(f))
    }

    fn unchanged(&self) -> bool {
        self.x.active_window() == Some(self.active) && self.x.core_focus().0 == self.focus
    }

    fn request(&self, w: Window, add: bool) -> Result<()> {
        if self.x.window_pid(w) == Some(self.pid) {
            let event =
                ClientMessageEvent::new(32, w, self.state, [u32::from(add), self.below, 0, 2, 0]);
            self.x
                .conn
                .send_event(
                    false,
                    self.x.root,
                    EventMask::SUBSTRUCTURE_NOTIFY | EventMask::SUBSTRUCTURE_REDIRECT,
                    event,
                )?
                .check()?;
        }
        Ok(())
    }

    fn below(&self, window: Window) -> bool {
        self.x
            .window_property(window, self.state, 64)
            .contains(&self.below)
    }

    fn dialog(&self) -> Option<Window> {
        self.x.client_list().into_iter().find(|&w| {
            self.x.transient_for(w) == Some(self.parent)
                && self.x.window_pid(w) == Some(self.pid)
                && self
                    .x
                    .window_property(w, self.state, 64)
                    .contains(&self.modal)
                && self.normal(w)
                && crate::x11::window_belongs_to_pid_on(&self.x.conn, w.into(), self.pid)
        })
    }

    fn settle(&self, req: Request<'_>) {
        // GTK may schedule a prompt on an edit timer. Its first map can
        // precede Openbox's raise, even after a modal vetoed further input.
        // A real selection ends the wait immediately.
        let mut prompt = false;
        let settled = desktop().confirm(Instant::now() + PROMPT_REACTION, || {
            if !self.unchanged() {
                return true;
            }
            prompt = self.dialog().is_some();
            prompt
        });
        if !settled && self.unchanged() && self.x.window_pid(self.parent) == Some(self.pid) {
            // The timer may already have fired while GTK is still inside
            // the callback constructing the dialog. Keep the target below
            // the user until its own event loop can answer again. A pong
            // only orders the read, it never proves a window or focus.
            let deadline = req.deadline(MAPPING_GUARD);
            if let Some(timeout) = deadline.checked_duration_since(Instant::now()) {
                crate::input::ping_client(&self.x.conn, Some(self.parent), timeout);
                prompt = self.unchanged() && self.dialog().is_some();
            }
        }
        if prompt {
            desktop().confirm(Instant::now() + RESTORE_LIMIT, || !self.unchanged());
        }
    }
}

struct Lowered(Layer);

impl Drop for Lowered {
    fn drop(&mut self) {
        let layer = &self.0;
        // Openbox otherwise reinserts the parent *over* its modal. Let
        // the transient follow its parent back to the normal layer last.
        let dialog = layer.unchanged().then(|| layer.dialog()).flatten();
        if let Some(w) = dialog {
            let _ = layer.request(w, true);
        }
        let _ = layer.request(layer.parent, false);
        if let Some(w) = dialog {
            let _ = layer.request(w, false);
        }
        if !desktop().confirm(Instant::now() + RESTORE_LIMIT, || {
            !layer.below(layer.parent) && dialog.is_none_or(|w| !layer.below(w))
        }) {
            tracing::warn!(
                window = layer.parent,
                "temporary background layer removal unconfirmed"
            );
        }
    }
}

pub(crate) fn accessibility<T>(
    req: Request<'_>,
    pid: u32,
    window: u64,
    body: impl FnOnce() -> Result<T>,
) -> Result<(T, Option<FocusGuardReport>)> {
    if DesktopMode::foreground() {
        return Ok((body()?, None));
    }
    let Some(layer) = Layer::begin(pid, window) else {
        return guarded(req, Some(pid), body);
    };
    Dispatch::current().check()?;
    let lowered = Lowered(layer);
    let layer = &lowered.0;
    layer.request(layer.parent, true)?;
    anyhow::ensure!(
        desktop().confirm(Instant::now() + RESTORE_LIMIT, || layer.below(layer.parent))
            && layer.unchanged(),
        "background stacking changed before accessibility input"
    );
    guarded(req, Some(pid), move || {
        let result = body();
        lowered.0.settle(req);
        // Include cleanup in the usual focus and stacking readback.
        drop(lowered);
        result
    })
}

#[cfg(test)]
mod tests {
    use super::can_change_layer;

    #[test]
    fn temporary_layer_never_moves_the_user_or_crosses_a_bystander() {
        assert!(can_change_layer(&[2, 3], 2, 3, |_| true));
        assert!(can_change_layer(&[1, 2, 3], 2, 3, |w| w != 1));
        for stack in [&[3, 2][..], &[2, 3, 4], &[1, 2, 3], &[2, 1, 3], &[3], &[]] {
            assert!(!can_change_layer(stack, 2, 3, |_| true), "{stack:?}");
        }
        assert!(!can_change_layer(&[2, 3], 2, 3, |w| w != 2));
        assert!(!can_change_layer(&[2, 3], 3, 3, |_| true));
    }
}
