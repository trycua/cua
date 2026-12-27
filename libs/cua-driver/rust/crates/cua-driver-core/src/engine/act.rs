// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The one order in which every action runs on every OS: prove the target,
//! show the cursor, place the focus, send. Nothing goes out before the target
//! is proven, and a refusal there has no effect.

use crate::os_backend::{Click, DeliveryOutcome, FocusClick, Input, Perform, Refusal};

/// An action of the pointer.
pub(crate) async fn point<B, T>(os: &B, input: Input<B, T>) -> Result<DeliveryOutcome, Refusal>
where
    B: Perform<T>,
    T: Send + Sync + 'static,
{
    if input.desktop {
        return os.on_screen(input).await;
    }
    let aim = os.aim(&input).await?;
    os.show(&input, &aim).await;
    send(os, input, aim).await
}

/// An action of the keyboard. A pixel names the widget that takes the keys, so
/// it gets the focus first.
pub(crate) async fn keys<B, T>(os: &B, input: Input<B, T>) -> Result<DeliveryOutcome, Refusal>
where
    B: Perform<T> + Perform<Click>,
    T: Send + Sync + 'static,
{
    if input.desktop {
        return Perform::<T>::on_screen(os, input).await;
    }
    let mut aim = Perform::<T>::aim(os, &input).await?;
    Perform::<T>::show(os, &input, &aim).await;
    if let Some(point) = input.point {
        if !Perform::<T>::focus_at(os, &input, &mut aim).await? {
            let click = FocusClick {
                pid: input.pid,
                window_id: input.window_id,
                point,
                native: false,
                parent: &input.call,
            };
            let foreground = input.call.delivery.is_foreground();
            click.send(os, foreground).await?;
        }
    }
    send(os, input, aim).await
}

async fn send<B, T>(
    os: &B,
    input: Input<B, T>,
    aim: <B as Perform<T>>::Aim,
) -> Result<DeliveryOutcome, Refusal>
where
    B: Perform<T>,
    T: Send + Sync + 'static,
{
    if input.call.delivery.is_foreground() {
        os.in_front(input, aim).await
    } else {
        os.behind(input, aim).await
    }
}
