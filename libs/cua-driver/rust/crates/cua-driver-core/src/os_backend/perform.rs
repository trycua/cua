// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The native steps of one pointer or keyboard action. The order they run in
//! is `engine::act`.

use super::{DeliveryOutcome, Input, OsBackend, Refusal};
use async_trait::async_trait;

/// How one OS performs the action `T`.
#[async_trait]
pub trait Perform<T: Send + Sync + 'static>: OsBackend {
    /// What the call is aimed at, proven to exist. It holds whatever native
    /// code needs until the input is sent, and lets go of it when dropped.
    type Aim: Send + Sync;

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
    async fn show(&self, _input: &Input<Self, T>, _aim: &Self::Aim) {}

    /// Keys only: put the focus on the widget at the point without a click.
    /// `false` when that needs one.
    async fn focus_at(
        &self,
        _input: &Input<Self, T>,
        _aim: &mut Self::Aim,
    ) -> Result<bool, Refusal> {
        Ok(false)
    }

    /// Send it without taking the focus, the pointer or the front window.
    async fn behind(
        &self,
        input: Input<Self, T>,
        aim: Self::Aim,
    ) -> Result<DeliveryOutcome, Refusal>;

    /// Send it while a guard holds the foreground
    /// ([`super::with_foreground`]).
    async fn in_front(
        &self,
        input: Input<Self, T>,
        aim: Self::Aim,
    ) -> Result<DeliveryOutcome, Refusal>;
}
