// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Linux input, on one of two routes.
//!
//! *Foreground* ([`foreground`], [`xtest`]): activate the target, confirm it
//! holds the focus, send real XTest input, then hand the focus back unless the
//! input opened a menu.
//!
//! *Background*: never touch the user's focus. [`virtual_pointer`] and
//! [`mpx_keyboard`] send real events from the session's own X master devices.
//! [`background`] addresses synthetic events to one window, for toolkits that
//! accept them. A target neither reaches is refused ([`delivery`]); it never
//! falls through to XTest, which would type into whatever has the focus.
//! Terminals are written through their pty instead ([`crate::tty`]).

pub mod action;
pub use action::Request;
/// Shared `delivery_mode` contract (background|foreground) — mirrors macOS
/// `tools::DeliveryMode` and Windows `input::delivery`.
pub mod delivery;
pub mod focus_guard;
pub mod foreground;
pub(crate) mod handback;
pub(crate) mod hover;
/// Low-latency ordered input batches for one target (embedders).
pub mod interactive;
pub(crate) mod mpx_keyboard;
mod mpx_owner;
mod xtest_drag;

pub use xtest_drag::gtk3_drag_available;
pub(crate) use xtest_drag::send_gtk3_drag;
/// One-shot targeted pointer/keyboard delivery with explicit
/// auto/background/foreground semantics (embedders).
pub mod targeted;

pub(crate) use focus_guard::FocusSnapshot;
pub(crate) use foreground::{ForegroundOptions, ForegroundReport};
pub(crate) use handback::FocusGuardReport;
pub use hover::clamp_dwell as clamp_hover_dwell;
pub(crate) use hover::{
    send_real_pointer_hover, send_virtual_pointer_hover, HoverObservation, VirtualPointerHover,
};
pub(crate) use mpx_keyboard::{
    real_keyboard_input_available, send_popup_keyboard_key, send_popup_keyboard_text_paced,
    send_virtual_keyboard_key,
};
pub use mpx_keyboard::{send_virtual_keyboard_text_paced, KeyboardDeliveryReport};

use crate::x11_mpx_pool::{
    self, PairPreference, ParkedSlave, SlavePool, XiDevice, UINPUT_POINTER_SUFFIX,
};
use crate::x11_text_plan::{self, KEY_DELAY_MS, SPARE_KEYCODE_BIND_SETTLE, SPARE_KEYCODE_IDLE};
use anyhow::{anyhow, bail, Context, Result};
use cua_driver_core::pacing::{is_batched, BATCH_UNITS};
use cursor_overlay::{OverlayCommand, OVERLAY};
use evdev::uinput::VirtualDevice;
use evdev::{AttributeSet, EventType, InputEvent, Key, RelativeAxisType};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::fs;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;
use std::sync::{Arc, LazyLock, Mutex};
use std::thread::sleep;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;

mod background;
mod client_sync;
mod effect;
mod keymap;
mod mpx;
mod typing;
mod virtual_pointer;
mod xi2;
mod xtest;

pub use background::*;
pub(crate) use client_sync::*;
pub use effect::*;
pub(crate) use keymap::*;
pub use mpx::*;
pub use typing::*;
pub(crate) use virtual_pointer::*;
use xi2::*;
pub use xtest::*;
