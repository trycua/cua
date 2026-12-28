// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The one order in which every action runs on every OS: prove the target,
//! show the cursor, place the focus, try accessibility, send. Nothing goes out
//! before the target is proven, and a refusal there has no effect. Only here
//! is the foreground taken for input, once per action.

mod value;
pub(crate) use value::set_value;

use crate::{
    drag_path::DragPath,
    os_backend::{
        with_foreground, AfterRelease, Aimed, Attempt, Click, Clicks, DeliveryOutcome, Drag, Drags,
        FocusClick, Foreground, Hover, Hovers, Input, Key, Keys, Menu, Menus, OsBackend, Perform,
        Refusal, Scroll, Scrolls, Text, Types,
    },
};

type Sent = Result<DeliveryOutcome, Refusal>;

/// Prove the target and show the cursor there.
async fn aimed<B: Perform<T>, T: Send + Sync + 'static>(
    os: &B,
    input: Input<B, T>,
) -> Result<Aimed<B, T>, Refusal> {
    let aim = os.aim(&input).await?;
    let act = Aimed { input, aim };
    os.show(&act).await;
    Ok(act)
}

/// [`aimed`] for an action of the keyboard. A pixel names the widget that
/// takes the keys, so it gets the focus first.
async fn focused<B: Clicks + Perform<T>, T: Send + Sync + 'static>(
    os: &B,
    input: Input<B, T>,
) -> Result<Aimed<B, T>, Refusal> {
    let mut act = aimed(os, input).await?;
    if let Some(point) = act.input.point {
        if !Perform::<T>::focus_at(os, &mut act).await? {
            let click = FocusClick {
                pid: act.input.pid,
                window_id: act.input.window_id,
                point,
                native: false,
                parent: &act.input.call,
            };
            let foreground = act.input.call.delivery.is_foreground();
            click.send(os, foreground).await?;
        }
    }
    Ok(act)
}

/// What the call takes to the front, if it asked to and needs to.
fn front<B: Perform<T>, T: Send + Sync + 'static>(os: &B, act: &Aimed<B, T>) -> Option<B::Front> {
    let asked = act.input.call.delivery.is_foreground();
    asked.then(|| os.front(act)).flatten()
}

/// Run `send` while a guard holds the foreground, returning its result and
/// the post-release update once the guard has dropped.
async fn with_front<B: OsBackend, T: Send + 'static>(
    os: &B,
    front: B::Front,
    send: impl FnOnce(&B, &B::ForegroundGuard) -> Result<T, Refusal> + Send + 'static,
) -> Result<(T, AfterRelease), Refusal> {
    let native = os.clone();
    os.in_turn(front, move |front| {
        with_foreground(
            || native.acquire_foreground(front),
            |guard| Ok::<_, Refusal>((send(&native, guard)?, guard.after())),
        )
    })
    .await?
}

/// Run `send` while a guard holds the foreground. What the guard saw is added
/// once the foreground was given back.
async fn held<B: OsBackend>(
    os: &B,
    front: B::Front,
    send: impl FnOnce(&B, &B::ForegroundGuard) -> Sent + Send + 'static,
) -> Sent {
    let (sent, after) = with_front(os, front, send).await?;
    Ok(after(sent))
}

pub(crate) async fn click<B: Clicks>(os: &B, input: Input<B, Click>) -> Sent {
    if input.desktop {
        return os.on_screen(input).await;
    }
    let mut act = aimed(os, input).await?;
    if let Attempt::Done(sent) = os.control_press(&mut act).await? {
        return Ok(sent);
    }
    match front(os, &act) {
        Some(front) => held(os, front, move |os, guard| os.fg_pointer(guard, &act)).await,
        None => os.bg_pointer(act).await,
    }
}

pub(crate) async fn hover<B: Hovers>(os: &B, input: Input<B, Hover>) -> Sent {
    if input.desktop {
        return os.on_screen(input).await;
    }
    let act = aimed(os, input).await?;
    match front(os, &act) {
        Some(front) => held(os, front, move |os, guard| os.fg_hover(guard, &act)).await,
        None => os.bg_hover(act).await,
    }
}

pub(crate) async fn drag<B: Drags>(os: &B, input: Input<B, Drag>) -> Sent {
    if input.desktop {
        return os.on_screen(input).await;
    }
    let act = aimed(os, input).await?;
    let [from, to] = os.drag_ends(&act);
    let path = DragPath::new(from, to, act.input.action.steps);
    let Some(front) = front(os, &act) else {
        return os.bg_drag(act, &path).await;
    };
    let follow = os.follow(&act, path);
    let send = held(os, front, move |os, guard| os.fg_drag(guard, &act, &path));
    tokio::join!(send, follow).0
}

pub(crate) async fn scroll<B: Scrolls>(os: &B, input: Input<B, Scroll>) -> Sent {
    if input.desktop {
        return os.on_screen(input).await;
    }
    let mut act = aimed(os, input).await?;
    if let Attempt::Done(sent) = os.control_scroll(&mut act).await? {
        return Ok(sent);
    }
    match front(os, &act) {
        Some(front) => held(os, front, move |os, guard| os.fg_scroll(guard, &act)).await,
        None => os.bg_scroll(act).await,
    }
}

pub(crate) async fn key<B: Clicks + Keys>(os: &B, input: Input<B, Key>) -> Sent {
    if input.desktop {
        return Perform::<Key>::on_screen(os, input).await;
    }
    let mut act = focused(os, input).await?;
    if let Attempt::Done(sent) = os.control_key(&mut act).await? {
        return Ok(sent);
    }
    match front(os, &act) {
        Some(front) => held(os, front, move |os, guard| os.fg_key(guard, &act)).await,
        None => os.bg_key(act).await,
    }
}

pub(crate) async fn type_text<B: Clicks + Types>(os: &B, input: Input<B, Text>) -> Sent {
    if input.desktop {
        return Perform::<Text>::on_screen(os, input).await;
    }
    let mut act = focused(os, input).await?;
    if let Attempt::Done(sent) = os.control_insert_text(&mut act).await? {
        return Ok(sent);
    }
    match front(os, &act) {
        Some(front) => held(os, front, move |os, guard| os.fg_text(guard, &act)).await,
        None => os.bg_text(act).await,
    }
}

pub(crate) async fn menu<B: Menus>(os: &B, menu: Menu) -> Sent {
    if let Attempt::Done(sent) = os.control_menu(&menu).await? {
        return Ok(sent);
    }
    let front = os.menu_front(&menu)?;
    held(os, front, move |os, guard| os.fg_menu(guard, &menu)).await
}

#[cfg(test)]
pub(crate) mod tests;
