// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Shared ordering for resolved input. The OS supplies its native target
//! and delivery functions. A guard never crosses an await.
mod value;
use crate::os::{with_foreground, DeliveryOutcome, FocusClick, Input, Os, Refusal};
use cua_driver_contract::ActionCommit;
pub use value::{focus_after_write, Edit};

pub type Sent = Result<DeliveryOutcome, Refusal>;

/// What a step on the control itself made of the call.
#[expect(clippy::large_enum_variant, reason = "one is made per call")]
pub enum Attempt {
    Done(DeliveryOutcome),
    /// Nothing was sent: this one takes real input.
    Fallback,
}

/// Input bound to the native target that passed the platform checks.
pub struct Aimed<O: Os, T, A = ()> {
    pub input: Input<O, T>,
    pub aim: A,
}

impl<O: Os, T: Send + Sync + 'static, A: Send + Sync + 'static> Aimed<O, T, A> {
    pub async fn prepare(
        os: &O,
        input: Input<O, T>,
        resolve: impl AsyncFnOnce(&O, &Input<O, T>) -> Result<A, Refusal>,
        show: impl AsyncFnOnce(&O, &Self),
    ) -> Result<Self, Refusal> {
        let aim = resolve(os, &input).await?;
        let act = Self { input, aim };
        show(os, &act).await;
        Ok(act)
    }

    /// Place keyboard focus with a full, guarded click only when required.
    pub async fn focus(&self, os: &O) -> Result<(), Refusal> {
        if let Some(point) = self.input.point {
            let click = FocusClick {
                pid: self.input.pid,
                window_id: self.input.window_id,
                point,
                native: self.input.call.pixels == crate::command::Pixels::Native,
                parent: &self.input.call,
            };
            click
                .send(os, self.input.call.delivery.is_foreground())
                .await?;
        }
        Ok(())
    }

    pub fn front(&self, os: &O, target: fn(&O, &Self) -> Option<O::Front>) -> Option<O::Front> {
        self.input
            .call
            .delivery
            .is_foreground()
            .then(|| target(os, self))
            .flatten()
    }

    pub async fn deliver(
        self,
        os: &O,
        target: fn(&O, &Self) -> Option<O::Front>,
        behind: impl AsyncFnOnce(&O, Self) -> Sent,
        send: fn(&O, &O::ForegroundGuard, &Self) -> Sent,
    ) -> Sent {
        match self.front(os, target) {
            Some(front) => held(os, front, move |os, guard| send(os, guard, &self)).await,
            None => behind(os, self).await,
        }
    }
}

impl<O: Os, A: Send + Sync + 'static> Aimed<O, crate::os::Drag, A> {
    /// Start one gesture. Every waypoint goes to both delivery modes.
    pub async fn stroke<F: std::future::Future<Output = ()> + Send + 'static>(
        self,
        os: &O,
        waypoints: Vec<(f64, f64)>,
        target: fn(&O, &Self) -> Option<O::Front>,
        behind: impl AsyncFnOnce(&O, Self, &crate::drag_path::DragPath) -> Sent,
        send: fn(&O, &O::ForegroundGuard, &Self, &crate::drag_path::DragPath) -> Sent,
        follow: impl FnOnce(&O, &Self, crate::drag_path::DragPath) -> F,
    ) -> Sent {
        let path =
            crate::drag_path::DragPath::through(waypoints, self.input.action.path.step_count());
        let Some(front) = self.front(os, target) else {
            return behind(os, self, &path).await;
        };
        let trail = follow(os, &self, path.clone());
        let gesture = held(os, front, move |os, guard| send(os, guard, &self, &path));
        tokio::join!(gesture, trail).0
    }
}

pub async fn menu<O: Os>(
    os: &O,
    menu: crate::os::Menu,
    attempt: Attempt,
    front: fn(&O, &crate::os::Menu) -> Result<O::Front, Refusal>,
    send: fn(&O, &O::ForegroundGuard, &crate::os::Menu) -> Sent,
) -> Sent {
    match attempt {
        Attempt::Done(sent) => Ok(sent),
        Attempt::Fallback => {
            held(os, front(os, &menu)?, move |os, guard| {
                send(os, guard, &menu)
            })
            .await
        }
    }
}

/// Run `send` while a guard holds the foreground. What the guard saw is added
/// once the foreground was given back, strictly inside `in_turn` on its
/// blocking thread: `AfterRelease` hooks may block or call `block_on`, so they
/// must never escape across `.await` onto a tokio async worker thread.
pub async fn held<B: Os>(
    os: &B,
    front: B::Front,
    send: impl FnOnce(&B, &B::ForegroundGuard) -> Sent + Send + 'static,
) -> Sent {
    let native = os.clone();
    os.in_turn(front, move |front| {
        let (sent, after) = with_foreground(
            || native.acquire_foreground(front),
            |guard| Ok::<_, Refusal>((send(&native, guard)?, B::after_release(guard))),
        )?;
        Ok(after(sent))
    })
    .await?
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
pub enum Held<'a, G, K> {
    Front(&'a G),
    Behind(&'a K),
}

impl<G, K> Held<'_, G, K> {
    pub fn mode(&self) -> crate::action_record::ActualDelivery {
        use crate::action_record::ActualDelivery;
        match self {
            Self::Front(_) => ActualDelivery::Foreground,
            Self::Behind(_) => ActualDelivery::Background,
        }
    }
}

/// Whether the app took a typed value as final, and what puts it in doubt.
#[derive(Debug, Default)]
pub struct Committed {
    pub state: Option<ActionCommit>,
    pub why: Option<String>,
}

#[cfg(test)]
pub(crate) mod tests;
