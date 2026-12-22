// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Background input synthesis for macOS.
//!
//! Two strategies:
//! 1. **AX action** (`element_index` path): `AXUIElementPerformAction` — pure
//!    RPC, works on hidden/backgrounded windows, no cursor move, no focus steal.
//! 2. **CGEvent / SkyLight** (`x, y` path): synthesize CGEvents and post them
//!    to the target pid. Prefers `SLEventPostToPid` (SkyLight SPI) over the
//!    public `CGEventPostToPid` to reach Catalyst/Chromium apps and trigger
//!    the activity-monitor tickle required for live-input detection.

pub mod appkit_activation;
pub mod ax_actions;
pub mod diagnostics;
pub mod electron_drag;
pub mod held_inputs;
pub mod hover;
pub mod input_source;
pub mod interactive;
pub mod keyboard;
pub mod mouse;
pub mod pointer_toolkit;
pub mod preemption;
pub mod skylight;
pub mod source;

pub use ax_actions::perform_ax_action;
pub use held_inputs::release_all_held_inputs;
pub use interactive::{
    GesturePhase, InteractiveDeliveryMode, InteractiveInputBatch, InteractiveInputConfig,
    InteractiveInputError, InteractiveInputEvent, InteractiveInputReceipt, InteractiveInputSession,
    KeyState, Modifier, PointerButton, PointerPhase,
};
pub use keyboard::{hotkey, press_key, type_text};
pub use mouse::click_at_xy;
pub use source::AGENT_EVENT_SOURCE_USER_DATA;
