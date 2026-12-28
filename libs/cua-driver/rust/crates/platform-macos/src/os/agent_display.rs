// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Virtual displays for the agent's windows, each owned by one session.

use std::sync::LazyLock;

use cua_driver_core::{
    os_backend::{DisplayAnswer, DisplayCommand, Refusal},
    session_resources::SessionResources,
};

use super::frame::parking;
use crate::virtual_display;

/// The displays each session created, removed when it ends.
static OWNED: LazyLock<SessionResources<u32>> = LazyLock::new(|| {
    SessionResources::new(|id| {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        let _ = virtual_display::remove(id);
    })
});

pub(super) async fn run(command: DisplayCommand) -> Result<DisplayAnswer, Refusal> {
    let failed = |error: String| Refusal::failed(format!("agent_display: {error}"));
    match command {
        DisplayCommand::Create {
            width,
            height,
            name,
            session,
        } => {
            let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
            let created = OWNED.create(
                session,
                move || virtual_display::create(width, height, &name),
                |info| info.display_id,
                |session, info| {
                    format!(
                        "session {session} ended while display {} was being created; it was removed",
                        info.display_id
                    )
                },
            );
            let created = created.await.map_err(Refusal::task)?;
            created.map(DisplayAnswer::Created).map_err(failed)
        }
        DisplayCommand::List => {
            // Held so no window parks or returns between the two reads.
            let journal = parking::lock();
            Ok(DisplayAnswer::Listed {
                displays: virtual_display::list(),
                parked: journal.parked(),
            })
        }
        DisplayCommand::Remove(id) => {
            let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
            virtual_display::remove(id).map_err(failed)?;
            OWNED.forget(id);
            Ok(DisplayAnswer::Removed(id))
        }
    }
}
