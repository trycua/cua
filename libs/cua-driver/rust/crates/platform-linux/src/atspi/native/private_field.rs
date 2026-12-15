// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Chromium exposes Text but not EditableText for some form fields.
//! Component.GrabFocus can raise the whole window. The entry's own
//! "activate" action can place a caret without doing that. Require positive
//! evidence on the original D-Bus object before sending any text.

use super::{
    action_names, bounded_for, call, do_action, is_enabled_state, live_accessible,
    shared_connection, toolkit_of, ObjectRef, REF_ACTION_BUDGET,
};
use anyhow::{anyhow, ensure, Context, Result};
use atspi::proxy::proxy_ext::ProxyExt;
use atspi::State;
use std::time::Duration;

pub(crate) fn prepare(object: &ObjectRef, select: bool) -> Result<()> {
    bounded_for(
        REF_ACTION_BUDGET,
        async {
            let conn = shared_connection().await?;
            let (acc, role) = live_accessible(conn, object).await?;
            ensure!(
                matches!(
                    role.to_ascii_lowercase().as_str(),
                    "entry" | "text" | "search box" | "textbox"
                ) && toolkit_of(&acc)
                    .await
                    .is_some_and(|s| s.eq_ignore_ascii_case("Chromium")),
                "private field editing requires a Chromium text box"
            );
            let proxies = acc.proxies().await?;
            let tp = proxies.text().await?;
            let mut activated = false;
            for _ in 0..10 {
                let state = call(acc.get_state())
                    .await
                    .context("field did not respond")??;
                ensure!(
                    is_enabled_state(&state)
                        && state.contains(State::Editable)
                        && !state.contains(State::ReadOnly)
                        && !state.contains(State::Defunct),
                    "field is not editable"
                );
                if state.contains(State::Focused) {
                    if !select {
                        return Ok(());
                    }
                    // A page can intercept Ctrl+A. Never replace text until
                    // the whole field (or the empty field) is selected.
                    let count = call(tp.character_count())
                        .await
                        .context("field length unavailable")??;
                    if count == 0
                        || (count > 0
                            && matches!(call(tp.get_selection(0)).await,
                    Some(Ok((0, end))) if end == count))
                    {
                        return Ok(());
                    }
                } else if !select && !activated {
                    let ap = proxies.action().await?;
                    let index = action_names(&ap)
                        .await
                        .iter()
                        .position(|a| a.eq_ignore_ascii_case("activate"))
                        .context("field does not expose activate")?;
                    crate::input::action::admit(|| ())?;
                    ensure!(
                        do_action(&ap, index as i32).await? == Some(true),
                        "field activation not acknowledged"
                    );
                    activated = true;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(anyhow!(
                "could not verify field focus or whole-field selection. No text sent"
            ))
        },
        || Err(anyhow!("field check timed out")),
    )
}
