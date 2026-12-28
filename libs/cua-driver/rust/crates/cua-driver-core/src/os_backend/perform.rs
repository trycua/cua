// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The native steps of each pointer and keyboard action. The order they run
//! in, and what follows when one of them can't do it, is `engine::act`.
//!
//! `control_*` acts on the control itself and says when it has no way to. `bg_*`
//! sends without taking the focus, the pointer or the front window. `fg_*`
//! takes the guard that holds the foreground, so it can't be called without
//! one.

use super::{
    Click, DeliveryOutcome, Drag, Hover, Input, Key, Menu, OsBackend, Refusal, Scroll, SignalToken,
    Text,
};
use crate::{action_record::ActionTransport, drag_path::DragPath};
use async_trait::async_trait;
use cua_driver_contract::ActionCommit;
use std::future::Future;

/// What a step on the control itself made of the call.
#[expect(clippy::large_enum_variant, reason = "one is made per call")]
pub enum Attempt {
    Done(DeliveryOutcome),
    /// Nothing was sent: this one takes real input.
    Fallback,
}

/// A call and the target it was proven to reach.
pub struct Aimed<B: Perform<T>, T: Send + Sync + 'static> {
    pub input: Input<B, T>,
    pub aim: B::Aim,
}

/// How one OS finds the target of the action `T`.
#[async_trait]
pub trait Perform<T: Send + Sync + 'static>: OsBackend {
    /// What the call is aimed at, proven to exist. It holds whatever native
    /// code needs until the input is sent, and lets go of it when dropped.
    type Aim: Send + Sync + 'static;

    /// Send to whatever has the pointer or the keyboard: the call names the
    /// desktop, not a window.
    async fn on_screen(&self, _input: Input<Self, T>) -> Result<DeliveryOutcome, Refusal> {
        Err(Refusal::failed("This action needs a window target."))
    }

    /// Prove the window, the element and the point, and that input of this
    /// kind can reach them in the mode the call names. Sends nothing and
    /// shows nothing.
    async fn aim(&self, input: &Input<Self, T>) -> Result<Self::Aim, Refusal>;

    /// Show the agent cursor where the action goes.
    async fn show(&self, _act: &Aimed<Self, T>) {}

    /// Keys only: put the focus on the widget at the point without a click.
    /// `false` when that needs one.
    async fn focus_at(&self, _act: &mut Aimed<Self, T>) -> Result<bool, Refusal> {
        Ok(false)
    }

    /// What a foreground call takes to the front. `None` when this one reaches
    /// its target from behind all the same.
    fn front(&self, act: &Aimed<Self, T>) -> Option<Self::Front>;
}

#[async_trait]
pub trait Clicks: Perform<Click> {
    async fn control_press(&self, _act: &mut Aimed<Self, Click>) -> Result<Attempt, Refusal> {
        Ok(Attempt::Fallback)
    }
    async fn bg_pointer(&self, act: Aimed<Self, Click>) -> Result<DeliveryOutcome, Refusal>;
    fn fg_pointer(
        &self,
        front: &Self::ForegroundGuard,
        act: &Aimed<Self, Click>,
    ) -> Result<DeliveryOutcome, Refusal>;
}

#[async_trait]
pub trait Hovers: Perform<Hover> {
    async fn bg_hover(&self, act: Aimed<Self, Hover>) -> Result<DeliveryOutcome, Refusal>;
    fn fg_hover(
        &self,
        _front: &Self::ForegroundGuard,
        _act: &Aimed<Self, Hover>,
    ) -> Result<DeliveryOutcome, Refusal> {
        Err(Refusal::failed("This OS has no foreground hover."))
    }
}

#[async_trait]
pub trait Drags: Perform<Drag> {
    /// Ordered waypoints, in the pixels the native steps send (at least 2).
    fn drag_waypoints(&self, act: &Aimed<Self, Drag>) -> Vec<(f64, f64)>;
    /// The agent cursor going along while a guard holds the foreground.
    fn follow(
        &self,
        _act: &Aimed<Self, Drag>,
        _path: DragPath,
    ) -> impl Future<Output = ()> + Send + 'static {
        std::future::ready(())
    }
    async fn bg_drag(
        &self,
        act: Aimed<Self, Drag>,
        path: &DragPath,
    ) -> Result<DeliveryOutcome, Refusal>;
    fn fg_drag(
        &self,
        front: &Self::ForegroundGuard,
        act: &Aimed<Self, Drag>,
        path: &DragPath,
    ) -> Result<DeliveryOutcome, Refusal>;
}

#[async_trait]
pub trait Scrolls: Perform<Scroll> {
    async fn control_scroll(&self, _act: &mut Aimed<Self, Scroll>) -> Result<Attempt, Refusal> {
        Ok(Attempt::Fallback)
    }
    async fn bg_scroll(&self, act: Aimed<Self, Scroll>) -> Result<DeliveryOutcome, Refusal>;
    fn fg_scroll(
        &self,
        front: &Self::ForegroundGuard,
        act: &Aimed<Self, Scroll>,
    ) -> Result<DeliveryOutcome, Refusal>;
}

#[async_trait]
pub trait Keys: Perform<Key> {
    async fn control_key(&self, _act: &mut Aimed<Self, Key>) -> Result<Attempt, Refusal> {
        Ok(Attempt::Fallback)
    }
    async fn bg_key(&self, act: Aimed<Self, Key>) -> Result<DeliveryOutcome, Refusal>;
    fn fg_key(
        &self,
        front: &Self::ForegroundGuard,
        act: &Aimed<Self, Key>,
    ) -> Result<DeliveryOutcome, Refusal>;
}

#[async_trait]
pub trait Types: Perform<Text> {
    async fn control_insert_text(&self, _act: &mut Aimed<Self, Text>) -> Result<Attempt, Refusal> {
        Ok(Attempt::Fallback)
    }
    async fn bg_text(&self, act: Aimed<Self, Text>) -> Result<DeliveryOutcome, Refusal>;
    fn fg_text(
        &self,
        front: &Self::ForegroundGuard,
        act: &Aimed<Self, Text>,
    ) -> Result<DeliveryOutcome, Refusal>;
}

/// What an accessibility write did.
pub enum Written {
    /// The control was judged by native code already.
    Done(DeliveryOutcome),
    /// The write was accepted, which proves nothing. Core reads it back.
    Accepted(DeliveryOutcome),
    /// Nothing was written: the control takes its value from keys alone.
    NeedsTyping,
}

/// What keeps keys on their way to the field while a value is typed.
pub enum Held<'a, B: Values> {
    Front(&'a B::ForegroundGuard),
    Behind(&'a B::KeyHold),
}

/// Whether the app took a typed value as final, and what puts it in doubt.
#[derive(Debug, Default)]
pub struct Committed {
    pub state: Option<ActionCommit>,
    pub why: Option<String>,
}

/// `set_value`. Every step but the first two blocks, and runs while the keys
/// are held.
#[async_trait]
pub trait Values: Perform<String> {
    async fn control_set_value(&self, act: &mut Aimed<Self, String>) -> Result<Written, Refusal>;

    /// Holds the keyboard on a window that stays behind.
    type KeyHold;
    /// Run `job` while keys sent from behind reach the field.
    async fn hold_keys<J>(
        &self,
        act: Aimed<Self, String>,
        job: J,
    ) -> Result<DeliveryOutcome, Refusal>
    where
        J: FnOnce(&Self::KeyHold, &Aimed<Self, String>) -> Result<DeliveryOutcome, Refusal>
            + Send
            + 'static;

    /// The route typed characters take.
    fn typed_by(&self, held: &Held<'_, Self>) -> ActionTransport;
    /// Whether a direct foreground write can leave keyboard focus elsewhere, so
    /// core should call [`Self::control_focus`] while holding the foreground.
    fn focus_written(&self, _act: &Aimed<Self, String>) -> bool {
        false
    }
    /// Give the field the keyboard focus.
    fn control_focus(
        &self,
        held: &Held<'_, Self>,
        act: &Aimed<Self, String>,
    ) -> Result<(), Refusal>;
    /// What the field shows, or `None` when it does not say.
    fn control_read_value(&self, act: &Aimed<Self, String>) -> Option<String>;
    /// Armed before keys go out, it ends a wait when the value may have changed.
    fn watch_value(&self, act: &Aimed<Self, String>) -> impl SignalToken;
    /// Select all of the old text, so that what is typed takes its place.
    fn select_value(&self, held: &Held<'_, Self>, act: &Aimed<Self, String>)
        -> Result<(), Refusal>;
    /// Whether keys sent now reach the field. Never moves the focus.
    fn keys_reach(&self, _act: &Aimed<Self, String>) -> bool {
        true
    }
    fn send_text_chunk(
        &self,
        held: &Held<'_, Self>,
        act: &Aimed<Self, String>,
        text: &str,
    ) -> Result<(), Refusal>;
    /// Delete the selection.
    fn delete_selection(
        &self,
        held: &Held<'_, Self>,
        act: &Aimed<Self, String>,
    ) -> Result<(), Refusal>;
    /// End the edit, so that the app takes the value.
    fn commit_value(
        &self,
        held: &Held<'_, Self>,
        act: &Aimed<Self, String>,
    ) -> Result<Committed, Refusal>;
    /// The field showed none of the keys and still reads as before. Write its
    /// value some other way, if there is one.
    fn without_keys(&self, _act: &Aimed<Self, String>) -> Option<Result<DeliveryOutcome, Refusal>> {
        None
    }
}

/// A command from an app's menus.
#[async_trait]
pub trait Menus: OsBackend {
    async fn control_menu(&self, menu: &Menu) -> Result<Attempt, Refusal>;
    /// What [`Self::fg_menu`] takes to the front when accessibility alone
    /// can't choose the command.
    fn menu_front(&self, menu: &Menu) -> Result<Self::Front, Refusal>;
    fn fg_menu(
        &self,
        front: &Self::ForegroundGuard,
        menu: &Menu,
    ) -> Result<DeliveryOutcome, Refusal>;
}

/// One OS with every pointer and keyboard action.
pub trait Desktop: Clicks + Hovers + Drags + Scrolls + Keys + Types + Values + Menus {}
impl<B: Clicks + Hovers + Drags + Scrolls + Keys + Types + Values + Menus> Desktop for B {}
