// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The native steps behind [`cua_driver_core::os_backend::OsBackend`]. Each
//! asks the desktop one thing and returns what it said; the order of the
//! steps, their state and the answer a client reads belong to core.

pub(crate) mod agent_display;
pub(crate) mod calc_cell;
pub(crate) mod click;
pub(crate) mod cover;
pub(crate) mod cursor;
pub(crate) mod drag;
pub(crate) mod frame;
pub(crate) mod front;
pub(crate) mod gate;
pub(crate) mod guarded;
pub(crate) mod hover;
pub(crate) mod key;
pub(crate) mod key_scope;
pub(crate) mod launch;
pub(crate) mod menu;
pub(crate) mod native;
pub(crate) mod observe;
pub(crate) mod pixel_focus;
pub(crate) mod pixel_route;
pub(crate) mod popup;
pub(crate) mod process;
pub(crate) mod px_frame;
pub(crate) mod refuse;
pub(crate) mod screen;
pub(crate) mod scroll;
pub(crate) mod text;
pub(crate) mod value;
pub(crate) mod window_target;
pub(crate) mod windows;

#[cfg(test)]
pub(crate) mod testing {
    use cua_driver_core::{os_backend::Refusal, protocol::ToolResult};

    /// The object a client reads beside the message.
    pub(crate) fn published(refusal: Refusal) -> serde_json::Value {
        ToolResult::from(refusal)
            .structured_content
            .unwrap_or_default()
    }

    pub(crate) trait Published {
        fn fields(self) -> serde_json::Value;
    }

    impl Published for Refusal {
        fn fields(self) -> serde_json::Value {
            published(self)
        }
    }
}
